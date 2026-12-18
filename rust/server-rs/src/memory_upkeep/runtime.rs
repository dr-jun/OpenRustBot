//! Async memory upkeep runtime: `CaptureBuffer`, quiet/tick timers, single-flight capture worker,
//! startup pending-capture restore, graceful shutdown persistence, pause/resume, and bot
//! drop/forget wiring (`server/memory-upkeep.ts`, `server/memory-capture.ts:261-335`,
//! `server/index.ts:5071-5095,5115-5127,5257-5281,9040,11928-11929,15159,15224`,
//! `server/routes/bot-patch.ts:721`).

use std::path::Path;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{Notify, oneshot};
use tokio::task::AbortHandle;

use crate::claude::ClaudeInstance;
use crate::js::{Obj, get, get_str, now_ms, trim, truthy};
use crate::memory_upkeep::capture::{CaptureBatch, CaptureTurn, worth_capturing};
use crate::memory_upkeep::dream::DreamConversation;
use crate::memory_upkeep::files::MemoryFiles;
use crate::memory_upkeep::run::{
    CAPTURE_GATHER_MS, CaptureAfterAskStep, CaptureOutcome, CapturePrepareStep, CaptureReport, Ctx,
    FIRST_TICK_MS, MODEL_TIMEOUT_MS, OrganizePrepareStep, TIDY_CHECK_MS, TidyMainPrepareStep,
    TidyTopicStep, UpkeepBot, UpkeepHost, Waiting, drop_queued, take_call, upkeep_enabled,
};
use crate::memory_upkeep::state::{CAPTURE_MAX_TURNS, save_pending, take_pending};
use crate::profile_learned::{append_about_me, commit_learned, plan_learned};
use crate::store::{Res, Store};
use crate::turn::App;
use crate::workspace::{ensure_workspace, memory_date, memory_source_label};

/// Maximum UTF-16 length of `profile.aboutMe` (`server/profile-learned.ts:93`).
const ABOUT_ME_MAX_CHARS: usize = 24_000;

type CaptureWaiter = oneshot::Sender<Res<CaptureReport>>;

struct PendingEntry {
    bot_id: String,
    thread_id: String,
    turns: Vec<CaptureTurn>,
    due_ms: i64,
    timer_gen: u64,
    timer_abort: Option<AbortHandle>,
}

/// Outcome of adding a turn to [`CaptureBuffer`].
pub(crate) enum BufferAddResult {
    /// Quiet timer should be armed for `quiet_ms` with token `timer_gen`.
    Armed {
        bot_id: String,
        thread_id: String,
        timer_gen: u64,
        quiet_ms: u64,
    },
    /// Hit `max_turns` (6) and flushed immediately (along with any sibling threads due within
    /// `gather_ms`).
    Flushed(Vec<CaptureBatch>),
}

/// `CaptureBuffer` (`server/memory-capture.ts:261-335`).
/// Preserves JS `Map` insertion order using a `Vec`.
pub struct CaptureBuffer {
    pending: Vec<PendingEntry>,
    max_turns: usize,
    gather_ms: i64,
    next_gen: u64,
}

impl Default for CaptureBuffer {
    fn default() -> Self {
        Self::new(CAPTURE_MAX_TURNS, CAPTURE_GATHER_MS)
    }
}

impl CaptureBuffer {
    pub fn new(max_turns: usize, gather_ms: i64) -> Self {
        Self {
            pending: Vec::new(),
            max_turns,
            gather_ms,
            next_gen: 0,
        }
    }

    pub(crate) fn add(
        &mut self,
        bot_id: &str,
        thread_id: &str,
        turn: CaptureTurn,
        now_ms: i64,
        quiet_ms: u64,
    ) -> BufferAddResult {
        let pos = match self
            .pending
            .iter()
            .position(|e| e.bot_id == bot_id && e.thread_id == thread_id)
        {
            Some(idx) => idx,
            None => {
                self.pending.push(PendingEntry {
                    bot_id: bot_id.to_owned(),
                    thread_id: thread_id.to_owned(),
                    turns: Vec::new(),
                    due_ms: 0,
                    timer_gen: 0,
                    timer_abort: None,
                });
                self.pending.len() - 1
            }
        };
        let entry = &mut self.pending[pos];
        entry.turns.push(turn);
        if let Some(handle) = entry.timer_abort.take() {
            handle.abort();
        }
        if entry.turns.len() >= self.max_turns {
            return BufferAddResult::Flushed(self.flush_key(bot_id, thread_id, now_ms));
        }
        self.next_gen = self.next_gen.wrapping_add(1);
        let timer_gen = self.next_gen;
        let entry = &mut self.pending[pos];
        entry.due_ms = now_ms.saturating_add(quiet_ms as i64);
        entry.timer_gen = timer_gen;
        BufferAddResult::Armed {
            bot_id: bot_id.to_owned(),
            thread_id: thread_id.to_owned(),
            timer_gen,
            quiet_ms,
        }
    }

    pub(crate) fn attach_timer(
        &mut self,
        bot_id: &str,
        thread_id: &str,
        timer_gen: u64,
        handle: AbortHandle,
    ) {
        if let Some(entry) = self
            .pending
            .iter_mut()
            .find(|e| e.bot_id == bot_id && e.thread_id == thread_id && e.timer_gen == timer_gen)
        {
            if let Some(old) = entry.timer_abort.replace(handle) {
                old.abort();
            }
        } else {
            handle.abort();
        }
    }

    pub(crate) fn fire_timer(
        &mut self,
        bot_id: &str,
        thread_id: &str,
        timer_gen: u64,
        now_ms: i64,
    ) -> Vec<CaptureBatch> {
        let matches = self
            .pending
            .iter()
            .any(|e| e.bot_id == bot_id && e.thread_id == thread_id && e.timer_gen == timer_gen);
        if !matches {
            return Vec::new();
        }
        self.flush_key(bot_id, thread_id, now_ms)
    }

    pub fn flush_key(&mut self, bot_id: &str, thread_id: &str, now_ms: i64) -> Vec<CaptureBatch> {
        let mut out = Vec::new();
        let Some(first) = self.emit_key(bot_id, thread_id) else {
            return out;
        };
        out.push(first);
        // Flushed together, sibling chats of the same bot due within `gather_ms` share one call.
        let by = now_ms.saturating_add(self.gather_ms);
        let siblings: Vec<(String, String)> = self
            .pending
            .iter()
            .filter(|waiting| waiting.bot_id == bot_id && waiting.due_ms <= by)
            .map(|waiting| (waiting.bot_id.clone(), waiting.thread_id.clone()))
            .collect();
        for (sib_bot, sib_thread) in siblings {
            if let Some(batch) = self.emit_key(&sib_bot, &sib_thread) {
                out.push(batch);
            }
        }
        out
    }

    fn emit_key(&mut self, bot_id: &str, thread_id: &str) -> Option<CaptureBatch> {
        let pos = self
            .pending
            .iter()
            .position(|e| e.bot_id == bot_id && e.thread_id == thread_id)?;
        let mut entry = self.pending.remove(pos);
        if let Some(handle) = entry.timer_abort.take() {
            handle.abort();
        }
        (!entry.turns.is_empty()).then_some(CaptureBatch {
            bot_id: entry.bot_id,
            thread_id: entry.thread_id,
            turns: entry.turns,
        })
    }

    pub fn flush_thread(&mut self, thread_id: &str, now_ms: i64) -> Vec<CaptureBatch> {
        let keys: Vec<(String, String)> = self
            .pending
            .iter()
            .filter(|e| e.thread_id == thread_id)
            .map(|e| (e.bot_id.clone(), e.thread_id.clone()))
            .collect();
        let mut out = Vec::new();
        for (bot_id, tid) in keys {
            out.extend(self.flush_key(&bot_id, &tid, now_ms));
        }
        out
    }

    pub fn drop_bot(&mut self, bot_id: &str) {
        let mut i = 0;
        while i < self.pending.len() {
            if self.pending[i].bot_id == bot_id {
                let mut entry = self.pending.remove(i);
                if let Some(handle) = entry.timer_abort.take() {
                    handle.abort();
                }
            } else {
                i += 1;
            }
        }
    }

    pub fn drain(&mut self) -> Vec<CaptureBatch> {
        let mut out = Vec::new();
        for mut entry in self.pending.drain(..) {
            if let Some(handle) = entry.timer_abort.take() {
                handle.abort();
            }
            if !entry.turns.is_empty() {
                out.push(CaptureBatch {
                    bot_id: entry.bot_id,
                    thread_id: entry.thread_id,
                    turns: entry.turns,
                });
            }
        }
        out
    }

    pub fn flush_all(&mut self, now_ms: i64) -> Vec<CaptureBatch> {
        let keys: Vec<(String, String)> = self
            .pending
            .iter()
            .map(|e| (e.bot_id.clone(), e.thread_id.clone()))
            .collect();
        let mut out = Vec::new();
        for (bot_id, thread_id) in keys {
            out.extend(self.flush_key(&bot_id, &thread_id, now_ms));
        }
        out
    }

    pub fn size(&self) -> usize {
        self.pending.len()
    }
}

/// Lock-protected async scheduler state for `App`'s memory upkeep.
/// Always acquired AFTER `store` (never before) and NEVER held across `.await`.
pub(crate) struct UpkeepRuntimeState {
    started: bool,
    generation: u64,
    paused: bool,
    worker_running: bool,
    tick_task: Option<AbortHandle>,
    stop_notify: Arc<Notify>,
    buffer: CaptureBuffer,
    queue: Vec<Waiting<CaptureWaiter>>,
    inflight: usize,
    idle_notify: Arc<Notify>,
}

impl Default for UpkeepRuntimeState {
    fn default() -> Self {
        Self {
            started: false,
            generation: 0,
            paused: false,
            worker_running: false,
            tick_task: None,
            stop_notify: Arc::new(Notify::new()),
            buffer: CaptureBuffer::default(),
            queue: Vec::new(),
            inflight: 0,
            idle_notify: Arc::new(Notify::new()),
        }
    }
}

impl UpkeepRuntimeState {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn paused(&self) -> bool {
        self.paused
    }
}

pub(crate) fn upkeep_bot_from(bot: &Obj) -> UpkeepBot {
    UpkeepBot {
        id: get_str(bot, "id").unwrap_or("").to_owned(),
        name: get_str(bot, "name").unwrap_or("").to_owned(),
        memory_upkeep: bot.get("memoryUpkeep").and_then(Value::as_bool),
        memory_enabled: bot.get("memoryEnabled").and_then(Value::as_bool),
    }
}

pub(crate) fn bot_is_busy(store: &Store, bot_id: &str) -> bool {
    let Some(bot) = store.bot(bot_id) else {
        return false;
    };
    truthy(get(bot, "busy"))
        || bot
            .get("tasks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|task| task.get("threadId").and_then(Value::as_str))
            .any(|thread_id| store.thread_busy(bot_id, thread_id))
}

/// `captureTurnFor` (`server/index.ts:5115-5127`): extracts the user prompt and bot reply for
/// `turn_id` on the thread's active path, skipping `peerAsk` turns.
pub(crate) fn capture_turn_for(
    store: &mut Store,
    thread_id: &str,
    turn_id: &str,
) -> Option<CaptureTurn> {
    let path = store.active_path(thread_id).ok()?;
    let reply_at = path.iter().rposition(|message| {
        get_str(message, "role") == Some("bot")
            && get_str(message, "kind") == Some("text")
            && get_str(message, "turnId") == Some(turn_id)
    })?;
    let asked = path[..reply_at].iter().rev().find(|message| {
        get_str(message, "role") == Some("user") && get_str(message, "kind") == Some("text")
    })?;
    if truthy(get(asked, "peerAsk")) {
        return None;
    }
    let person = get_str(asked, "text").unwrap_or("").to_owned();
    let bot = get_str(&path[reply_at], "text").unwrap_or("").to_owned();
    let owner = get(asked, "sender").is_none();
    Some(CaptureTurn {
        person,
        bot,
        owner: Some(owner),
        turn_id: Some(turn_id.to_owned()),
        room: None,
    })
}

/// Live host adapter backed by `App` + `Store` for synchronous steps between awaits.
/// Never performs blocking model calls (`ask` always returns `None`); async callers invoke
/// `SessionPool::generate_text` outside all locks.
struct LiveUpkeepHost<'a> {
    app: &'a App,
    store: &'a Store,
    generation: u64,
    paused: bool,
}

impl<'a> LiveUpkeepHost<'a> {
    fn new(app: &'a App, store: &'a Store, generation: u64, paused: bool) -> Self {
        Self {
            app,
            store,
            generation,
            paused,
        }
    }
}

impl UpkeepHost for LiveUpkeepHost<'_> {
    fn bots(&self) -> Vec<UpkeepBot> {
        self.store.bots.iter().map(upkeep_bot_from).collect()
    }

    fn bot(&self, id: &str) -> Option<UpkeepBot> {
        self.store.bot(id).map(upkeep_bot_from)
    }

    fn has_text_engine(&self, bot_id: &str) -> bool {
        self.store
            .bot(bot_id)
            .is_some_and(|bot| self.app.bot_has_text_engine(bot))
    }

    fn ask(&mut self, _bot_id: &str, _prompt: &str, _timeout_ms: i64) -> Option<String> {
        None
    }

    fn busy(&self, bot_id: &str) -> bool {
        bot_is_busy(self.store, bot_id)
    }

    fn add_to_about_me(&mut self, bot_id: &str, bot_name: &str, texts: &[String]) -> usize {
        let now = now_ms();
        let today = memory_date(now, &self.app.time_zone);
        self.app
            .learn_about_me(self.store, bot_id, bot_name, texts, &today, now)
    }

    fn source_label(&self, bot_id: &str, thread_id: &str) -> String {
        let task_title = self
            .store
            .task_by_thread(bot_id, thread_id)
            .and_then(|t| get_str(t, "title"));
        memory_source_label(None, task_title, thread_id)
    }

    fn may_capture(&self, _bot_id: &str, _thread_id: &str) -> bool {
        // `server/index.ts:5078-5082`: any non-room, non-cloud-guest thread stays capturable
        // even if the thread was deleted while its capture batch was buffered.
        true
    }

    fn can_dream(&self) -> bool {
        false
    }

    fn conversations(&mut self, _bot_id: &str, _since: f64) -> Vec<DreamConversation> {
        Vec::new()
    }

    fn dreamer(&self) -> Option<String> {
        None
    }

    fn tidy_hour(&self) -> i64 {
        self.app.tidy_hour()
    }

    fn now_ms(&self) -> i64 {
        now_ms()
    }

    fn wall_ms(&self) -> i64 {
        now_ms()
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn paused(&self) -> bool {
        self.paused
    }

    fn log(&mut self, line: &str) {
        println!("{line}");
    }
}

struct InflightGuard {
    app: Arc<App>,
}

impl InflightGuard {
    fn enter(app: &Arc<App>) -> Self {
        let mut rt = app.upkeep_runtime();
        rt.inflight += 1;
        drop(rt);
        Self { app: app.clone() }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut rt = self.app.upkeep_runtime();
        rt.inflight = rt.inflight.saturating_sub(1);
        if rt.inflight == 0 {
            rt.idle_notify.notify_waiters();
        }
    }
}

impl App {
    pub(crate) fn upkeep_runtime(&self) -> MutexGuard<'_, UpkeepRuntimeState> {
        self.upkeep_runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// `aboutMeFacts.learn` (`server/about-me.ts:44-53`, `server/index.ts:5065-5066`).
    pub(crate) fn learn_about_me(
        &self,
        store: &Store,
        bot_id: &str,
        bot_name: &str,
        texts: &[String],
        today: &str,
        now_ms: i64,
    ) -> usize {
        let data_dir = &store.data_dir;
        let current = self.about_me();
        let facts = plan_learned(data_dir, bot_id, bot_name, texts, &current, today, now_ms);
        if facts.is_empty() {
            return 0;
        }
        let lines: Vec<String> = facts.iter().map(|f| f.line.clone()).collect();
        let Some(next) = append_about_me(&current, &lines, ABOUT_ME_MAX_CHARS) else {
            return 0;
        };
        if self.save_about_me(data_dir, &next).is_err() {
            return 0;
        }
        let _ = commit_learned(data_dir, &facts);
        self.broadcast_config_changed(store);
        facts.len()
    }

    /// Resolves the fixture-gated `ClaudeInstance` and bot metadata for a background text call.
    fn background_target_for(
        &self,
        bot_id: &str,
    ) -> Option<(ClaudeInstance, String, Option<String>, std::path::PathBuf)> {
        let store = self.store();
        let bot = store.bot(bot_id)?;
        let instance_id = bot
            .get("modelSelection")
            .and_then(Value::as_object)
            .and_then(|m| get_str(m, "instanceId"))?;
        let engine = self.engines.get(instance_id)?;
        if !engine.launch_is_ported() {
            return None;
        }
        let bot_name = get_str(bot, "name").unwrap_or("").to_owned();
        let section = get_str(bot, "section")
            .map(str::to_owned)
            .filter(|s| !s.is_empty());
        Some((engine.clone(), bot_name, section, store.data_dir.clone()))
    }

    /// Runs one background memory-upkeep text call behind the spend-limit check and appends its
    /// usage row to `<data>/usage/<YYYY-MM>.jsonl` (`server/side-jobs.ts:138-159`).
    async fn run_upkeep_text_call(
        &self,
        bot_id: &str,
        prompt: &str,
        timeout_ms: u64,
        cancel: Arc<Notify>,
    ) -> Option<String> {
        let (engine, bot_name, section, data_dir) = self.background_target_for(bot_id)?;
        let cfg = self.live_config_json();
        if let Err(reason) = crate::usage_ledger::check_side_job_budget(
            &data_dir,
            &cfg,
            &engine.env,
            false,
            now_ms(),
        ) {
            println!("memory upkeep: skipped model call for {bot_id}: {reason}");
            return None;
        }
        let outcome = self
            .sessions
            .generate_text_with_usage(&engine, prompt, timeout_ms, Some(cancel))
            .await;
        if let Some(usage) = outcome.usage {
            let row = crate::usage_ledger::UsageRowInput {
                bot_id: bot_id.to_owned(),
                bot_name,
                section,
                thread_id: format!("memory-{}", uuid::Uuid::new_v4()),
                instance_id: engine.instance_id.clone(),
                driver_kind: "claudeAgent".to_owned(),
                model: usage.model,
                input: usage.input.unwrap_or(0),
                output: usage.output.unwrap_or(0),
                cached_input: usage.cached_input,
                cost_usd: usage.cost_usd,
                trigger_bot_id: bot_id.to_owned(),
                at_ms: now_ms(),
            };
            let _ = crate::usage_ledger::append_usage_row(&data_dir, &row);
        }
        outcome.text
    }

    /// `memoryUpkeep.start()` (`server/memory-upkeep.ts:911-934`, `server/index.ts:15159`).
    /// Takes `memory-capture-pending.json` (reading and deleting it before replay), restores saved
    /// turns into the buffer, and schedules the 60s first tick and 10m recurring tick.
    pub fn start_memory_upkeep(self: &Arc<Self>) {
        self.start_memory_upkeep_with_timings(FIRST_TICK_MS as u64, TIDY_CHECK_MS as u64);
    }

    /// Testable variant of [`Self::start_memory_upkeep`] with explicit tick timings.
    pub fn start_memory_upkeep_with_timings(
        self: &Arc<Self>,
        first_tick_ms: u64,
        tick_interval_ms: u64,
    ) {
        let started_gen = {
            let mut rt = self.upkeep_runtime();
            if rt.started {
                return;
            }
            rt.started = true;
            rt.generation
        };

        let restored: Vec<(String, String, CaptureTurn)> = {
            let mut store = self.store();
            let pending = take_pending(&store.data_dir);
            let mut out = Vec::new();
            for saved in pending {
                if !upkeep_enabled(store.bot(&saved.bot_id).map(upkeep_bot_from).as_ref()) {
                    continue;
                }
                if store
                    .bot_by_thread(&saved.thread_id)
                    .and_then(|b| get_str(b, "id"))
                    != Some(saved.bot_id.as_str())
                {
                    continue;
                }
                for turn_id in saved.turn_ids {
                    if let Some(turn) = capture_turn_for(&mut store, &saved.thread_id, &turn_id)
                        && (!trim(&turn.person).is_empty() || !trim(&turn.bot).is_empty())
                    {
                        out.push((saved.bot_id.clone(), saved.thread_id.clone(), turn));
                    }
                }
            }
            out
        };

        for (bot_id, thread_id, turn) in restored {
            self.buffer_add_turn(&bot_id, &thread_id, turn);
        }

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let weak = Arc::downgrade(self);
            let first_dur = Duration::from_millis(first_tick_ms.max(1));
            let interval_dur = Duration::from_millis(tick_interval_ms.max(1));
            let task = handle.spawn(async move {
                // Match `server/memory-upkeep.ts:930-933`: one-shot first tick at `start + 60s`
                // and a recurring fixed-phase interval anchored at `start + k * 10m`.
                let start = tokio::time::Instant::now();
                let mut recurring = tokio::time::interval_at(start + interval_dur, interval_dur);
                recurring.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let first_sleep = tokio::time::sleep_until(start + first_dur);
                tokio::pin!(first_sleep);
                let mut first_done = false;
                loop {
                    tokio::select! {
                        () = &mut first_sleep, if !first_done => {
                            first_done = true;
                        }
                        _ = recurring.tick() => {}
                    }
                    let Some(app) = weak.upgrade() else {
                        return;
                    };
                    let still_gen = app.upkeep_runtime().generation == started_gen;
                    if !still_gen {
                        return;
                    }
                    app.run_memory_upkeep_tick().await;
                }
            });
            let abort = task.abort_handle();
            let mut rt = self.upkeep_runtime();
            if rt.started && rt.generation == started_gen {
                if let Some(old) = rt.tick_task.replace(abort) {
                    old.abort();
                }
            } else {
                abort.abort();
            }
        }
    }

    /// `memoryUpkeep.stop()` (`server/memory-upkeep.ts:935-947`, `server/index.ts:15224`).
    pub fn stop_memory_upkeep(&self) {
        let now = now_ms();
        let (waiting, waiters) = {
            let mut rt = self.upkeep_runtime();
            rt.generation = rt.generation.wrapping_add(1);
            rt.started = false;
            if let Some(handle) = rt.tick_task.take() {
                handle.abort();
            }
            rt.stop_notify.notify_waiters();
            let mut waiting = Vec::new();
            let mut waiters = Vec::new();
            for entry in rt.queue.drain(..) {
                if let Some(tx) = entry.done {
                    waiters.push(tx);
                }
                waiting.push(entry.batch);
            }
            waiting.extend(rt.buffer.drain());
            (waiting, waiters)
        };
        for tx in waiters {
            let _ = tx.send(Ok(CaptureReport::empty(now, "kept for the next start")));
        }
        let data_dir = self.store().data_dir.clone();
        save_pending(&data_dir, &waiting);
        self.memory_upkeep().flush(&data_dir);
    }

    /// `memoryUpkeep.pause()` (`server/memory-upkeep.ts:948-950`, `server/index.ts:11928`).
    pub fn pause_memory_upkeep(&self) {
        self.upkeep_runtime().paused = true;
    }

    /// `memoryUpkeep.resume()` (`server/memory-upkeep.ts:951-954`, `server/index.ts:11929`).
    pub fn resume_memory_upkeep(self: &Arc<Self>) {
        let mut rt = self.upkeep_runtime();
        rt.paused = false;
        self.kick_worker_locked(&mut rt);
    }

    /// `memoryUpkeep.noteTurn` when the caller already holds `store` (`deliver` on `turn.completed`).
    pub(crate) fn note_memory_turn_with_store(
        self: &Arc<Self>,
        store: &Store,
        bot_id: &str,
        thread_id: &str,
        turn: CaptureTurn,
    ) {
        if !upkeep_enabled(store.bot(bot_id).map(upkeep_bot_from).as_ref()) {
            return;
        }
        if trim(&turn.person).is_empty() && trim(&turn.bot).is_empty() {
            return;
        }
        self.buffer_add_turn(bot_id, thread_id, turn);
    }

    /// `memoryUpkeep.noteTurn` (`server/memory-upkeep.ts:879-883`).
    pub fn note_memory_turn(self: &Arc<Self>, bot_id: &str, thread_id: &str, turn: CaptureTurn) {
        let enabled = {
            let store = self.store();
            upkeep_enabled(store.bot(bot_id).map(upkeep_bot_from).as_ref())
        };
        if !enabled {
            return;
        }
        if trim(&turn.person).is_empty() && trim(&turn.bot).is_empty() {
            return;
        }
        self.buffer_add_turn(bot_id, thread_id, turn);
    }

    fn buffer_add_turn(self: &Arc<Self>, bot_id: &str, thread_id: &str, turn: CaptureTurn) {
        let now = now_ms();
        let quiet_ms = self.capture_quiet_ms();
        let mut rt = self.upkeep_runtime();
        match rt.buffer.add(bot_id, thread_id, turn, now, quiet_ms) {
            BufferAddResult::Flushed(batches) => {
                self.enqueue_flushed_locked(&mut rt, batches);
            }
            BufferAddResult::Armed {
                bot_id,
                thread_id,
                timer_gen,
                quiet_ms,
            } => {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let weak = Arc::downgrade(self);
                    let b = bot_id.clone();
                    let t = thread_id.clone();
                    let task = handle.spawn(async move {
                        tokio::time::sleep(Duration::from_millis(quiet_ms.max(1))).await;
                        if let Some(app) = weak.upgrade() {
                            app.on_buffer_timer(&b, &t, timer_gen);
                        }
                    });
                    rt.buffer
                        .attach_timer(&bot_id, &thread_id, timer_gen, task.abort_handle());
                }
            }
        }
    }

    fn on_buffer_timer(self: &Arc<Self>, bot_id: &str, thread_id: &str, timer_gen: u64) {
        let now = now_ms();
        let mut rt = self.upkeep_runtime();
        let batches = rt.buffer.fire_timer(bot_id, thread_id, timer_gen, now);
        self.enqueue_flushed_locked(&mut rt, batches);
    }

    /// `memoryUpkeep.flushThread` (`server/memory-upkeep.ts:884`).
    pub fn flush_memory_thread(self: &Arc<Self>, thread_id: &str) {
        let now = now_ms();
        let mut rt = self.upkeep_runtime();
        let batches = rt.buffer.flush_thread(thread_id, now);
        self.enqueue_flushed_locked(&mut rt, batches);
    }

    /// `memoryUpkeep.dropBot` (`server/memory-upkeep.ts:885-888`, `server/routes/bot-patch.ts:721`).
    pub fn drop_bot_memory_upkeep(&self, bot_id: &str) {
        let now = now_ms();
        let dropped = {
            let mut rt = self.upkeep_runtime();
            rt.buffer.drop_bot(bot_id);
            drop_queued(&mut rt.queue, bot_id, now)
        };
        for (tx, report) in dropped {
            let _ = tx.send(Ok(report));
        }
    }

    /// `memoryUpkeep.forgetBot` (`server/memory-upkeep.ts:889-898`, `server/index.ts:9040`).
    pub fn forget_bot_memory_upkeep(&self, data_dir: &Path, bot_id: &str) {
        self.drop_bot_memory_upkeep(bot_id);
        self.memory_upkeep().forget_bot(data_dir, bot_id);
    }

    /// `memoryUpkeep.capture(batch)` (`server/memory-upkeep.ts:899`).
    pub async fn capture_memory_batch(self: &Arc<Self>, batch: CaptureBatch) -> Res<CaptureReport> {
        let (tx, rx) = oneshot::channel();
        {
            let mut rt = self.upkeep_runtime();
            rt.queue.push(Waiting {
                batch,
                done: Some(tx),
            });
            self.kick_worker_locked(&mut rt);
        }
        rx.await
            .unwrap_or_else(|_| Ok(CaptureReport::empty(now_ms(), "upkeep stopped")))
    }

    /// `memoryUpkeep.idle()` (`server/memory-upkeep.ts:955-957`).
    pub async fn memory_upkeep_idle(&self) {
        loop {
            let notify = {
                let rt = self.upkeep_runtime();
                if rt.inflight == 0 {
                    return;
                }
                rt.idle_notify.clone()
            };
            notify.notified().await;
        }
    }

    /// Number of threads currently buffered (test/diagnostic helper).
    #[cfg(test)]
    pub(crate) fn upkeep_buffer_size(&self) -> usize {
        self.upkeep_runtime().buffer.size()
    }

    fn enqueue_flushed_locked(
        self: &Arc<Self>,
        rt: &mut UpkeepRuntimeState,
        batches: Vec<CaptureBatch>,
    ) {
        let mut added = false;
        for batch in batches {
            // A test or a pleasantry has nothing to keep, so it costs no call (`worthCapturing`).
            if worth_capturing(&batch.turns) {
                rt.queue.push(Waiting { batch, done: None });
                added = true;
            }
        }
        if added {
            self.kick_worker_locked(rt);
        }
    }

    fn kick_worker_locked(self: &Arc<Self>, rt: &mut UpkeepRuntimeState) {
        if rt.worker_running || rt.paused || rt.queue.is_empty() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        rt.worker_running = true;
        rt.inflight += 1;
        let app = self.clone();
        handle.spawn(async move {
            app.run_capture_worker().await;
        });
    }

    async fn run_capture_worker(self: Arc<Self>) {
        // Guard decrements `inflight` on normal exit or panic; `kick_worker_locked` already
        // incremented `inflight` synchronously before spawning.
        struct WorkerCleanup {
            app: Arc<App>,
        }
        impl Drop for WorkerCleanup {
            fn drop(&mut self) {
                let mut rt = self.app.upkeep_runtime();
                rt.worker_running = false;
                rt.inflight = rt.inflight.saturating_sub(1);
                if rt.inflight == 0 {
                    rt.idle_notify.notify_waiters();
                }
                if !rt.paused && !rt.queue.is_empty() {
                    self.app.kick_worker_locked(&mut rt);
                }
            }
        }
        let _cleanup = WorkerCleanup { app: self.clone() };

        let started = self.upkeep_runtime().generation;
        // Chats flushed together are all queued before the first call takes its share
        // (`await Promise.resolve()` at `server/memory-upkeep.ts:510`).
        tokio::task::yield_now().await;

        loop {
            let call = {
                let mut rt = self.upkeep_runtime();
                if rt.generation != started || rt.paused {
                    break;
                }
                match take_call(&mut rt.queue) {
                    Some(call) => call,
                    None => break,
                }
            };
            let bot_id = call[0].batch.bot_id.clone();
            let (batches, callers): (Vec<CaptureBatch>, Vec<Option<CaptureWaiter>>) = call
                .into_iter()
                .map(|entry| (entry.batch, entry.done))
                .unzip();
            let callers: Vec<CaptureWaiter> = callers.into_iter().flatten().collect();

            match self.run_capture_call_async(&batches).await {
                Ok(outcome) => {
                    if !outcome.requeue.is_empty() {
                        let mut rt = self.upkeep_runtime();
                        for (i, batch) in outcome.requeue.into_iter().enumerate() {
                            rt.queue.insert(i, Waiting { batch, done: None });
                        }
                    }
                    for tx in callers {
                        let _ = tx.send(Ok(outcome.report.clone()));
                    }
                }
                Err(error) => {
                    println!("memory upkeep: capture failed for {bot_id}: {error}");
                    for tx in callers {
                        let _ = tx.send(Err(error.clone()));
                    }
                }
            }
        }
    }

    /// Runs `batched(() => captureCall(batches), true)` without holding any mutex across `.await`.
    async fn run_capture_call_async(
        self: &Arc<Self>,
        batches: &[CaptureBatch],
    ) -> Res<CaptureOutcome> {
        let batch_id = self.memory_upkeep().begin_batch(true);
        let result = self.capture_call_steps_async(batches).await;
        let data_dir = self.store().data_dir.clone();
        self.memory_upkeep().end_batch(&data_dir, batch_id);
        result
    }

    async fn capture_call_steps_async(
        self: &Arc<Self>,
        batches: &[CaptureBatch],
    ) -> Res<CaptureOutcome> {
        let (pending, cancel) = {
            let (generation, paused, stop_notify) = {
                let rt = self.upkeep_runtime();
                (rt.generation, rt.paused, rt.stop_notify.clone())
            };
            let store = self.store();
            let mut host = LiveUpkeepHost::new(self, &store, generation, paused);
            let mut journal = self.memory_journal();
            let mut upkeep = self.memory_upkeep();
            let mut cx = Ctx {
                files: MemoryFiles {
                    data_dir: &store.data_dir,
                    db: Some(&store.db),
                    tz: &self.time_zone,
                },
                journal: &mut journal,
                host: &mut host,
            };
            match upkeep.capture_prepare(&mut cx, batches)? {
                CapturePrepareStep::Done(outcome) => return Ok(outcome),
                CapturePrepareStep::Ask(pending) => (pending, stop_notify),
            }
        };

        let answer = self
            .run_upkeep_text_call(
                &pending.bot_id,
                &pending.prompt,
                MODEL_TIMEOUT_MS as u64,
                cancel,
            )
            .await;

        let org_pending = {
            let (generation, paused) = {
                let rt = self.upkeep_runtime();
                (rt.generation, rt.paused)
            };
            let store = self.store();
            let mut host = LiveUpkeepHost::new(self, &store, generation, paused);
            let mut journal = self.memory_journal();
            let mut upkeep = self.memory_upkeep();
            let mut cx = Ctx {
                files: MemoryFiles {
                    data_dir: &store.data_dir,
                    db: Some(&store.db),
                    tz: &self.time_zone,
                },
                journal: &mut journal,
                host: &mut host,
            };
            match upkeep.capture_after_ask(&mut cx, pending, answer)? {
                CaptureAfterAskStep::Done(outcome) => return Ok(outcome),
                CaptureAfterAskStep::NeedOrganize(org) => org,
            }
        };

        let organized = self.run_organize_async(&org_pending.bot_id).await?;

        let (generation, paused) = {
            let rt = self.upkeep_runtime();
            (rt.generation, rt.paused)
        };
        let store = self.store();
        let mut host = LiveUpkeepHost::new(self, &store, generation, paused);
        let mut journal = self.memory_journal();
        let mut upkeep = self.memory_upkeep();
        let mut cx = Ctx {
            files: MemoryFiles {
                data_dir: &store.data_dir,
                db: Some(&store.db),
                tz: &self.time_zone,
            },
            journal: &mut journal,
            host: &mut host,
        };
        Ok(upkeep.capture_finish(&mut cx, org_pending, organized))
    }

    async fn run_organize_async(self: &Arc<Self>, bot_id: &str) -> Res<usize> {
        let (pending, cancel) = {
            let (generation, paused, stop_notify) = {
                let rt = self.upkeep_runtime();
                (rt.generation, rt.paused, rt.stop_notify.clone())
            };
            let store = self.store();
            let mut host = LiveUpkeepHost::new(self, &store, generation, paused);
            let mut journal = self.memory_journal();
            let mut upkeep = self.memory_upkeep();
            let mut cx = Ctx {
                files: MemoryFiles {
                    data_dir: &store.data_dir,
                    db: Some(&store.db),
                    tz: &self.time_zone,
                },
                journal: &mut journal,
                host: &mut host,
            };
            match upkeep.organize_prepare(&mut cx, bot_id)? {
                OrganizePrepareStep::Done(n) => return Ok(n),
                OrganizePrepareStep::Ask(pending) => (pending, stop_notify),
            }
        };

        let answer = self
            .run_upkeep_text_call(
                &pending.bot_id,
                &pending.prompt,
                MODEL_TIMEOUT_MS as u64,
                cancel,
            )
            .await;

        let (generation, paused) = {
            let rt = self.upkeep_runtime();
            (rt.generation, rt.paused)
        };
        let store = self.store();
        let mut host = LiveUpkeepHost::new(self, &store, generation, paused);
        let mut journal = self.memory_journal();
        let mut upkeep = self.memory_upkeep();
        let mut cx = Ctx {
            files: MemoryFiles {
                data_dir: &store.data_dir,
                db: Some(&store.db),
                tz: &self.time_zone,
            },
            journal: &mut journal,
            host: &mut host,
        };
        upkeep.organize_apply(&mut cx, pending, answer)
    }

    /// `memoryUpkeep.tick()` (`server/memory-upkeep.ts:852-876`): runs scheduled tidy for due,
    /// non-busy bots inside one write batch (dream is not wired because proactive dreamer is not
    /// ported).
    pub async fn run_memory_upkeep_tick(self: &Arc<Self>) {
        let _inflight = InflightGuard::enter(self);
        let started = {
            let rt = self.upkeep_runtime();
            if rt.paused {
                return;
            }
            rt.generation
        };
        let batch_id = self.memory_upkeep().begin_batch(false);
        let bots: Vec<UpkeepBot> = {
            let store = self.store();
            store.bots.iter().map(upkeep_bot_from).collect()
        };
        for bot in bots {
            {
                let rt = self.upkeep_runtime();
                if rt.generation != started || rt.paused {
                    break;
                }
            }
            if !upkeep_enabled(Some(&bot)) {
                continue;
            }
            let should_tidy = {
                let (generation, paused) = {
                    let rt = self.upkeep_runtime();
                    (rt.generation, rt.paused)
                };
                let store = self.store();
                if bot_is_busy(&store, &bot.id) {
                    false
                } else {
                    let mut host = LiveUpkeepHost::new(self, &store, generation, paused);
                    let mut journal = self.memory_journal();
                    let mut upkeep = self.memory_upkeep();
                    let cx = Ctx {
                        files: MemoryFiles {
                            data_dir: &store.data_dir,
                            db: Some(&store.db),
                            tz: &self.time_zone,
                        },
                        journal: &mut journal,
                        host: &mut host,
                    };
                    upkeep.due(&cx, &bot.id)
                }
            };
            if should_tidy && let Err(error) = self.run_tidy_async(&bot.id).await {
                println!("memory upkeep: tidy failed for {}: {error}", bot.id);
            }
        }
        let data_dir = self.store().data_dir.clone();
        self.memory_upkeep().end_batch(&data_dir, batch_id);
    }

    async fn run_tidy_async(self: &Arc<Self>, bot_id: &str) -> Res<()> {
        let batch_id = self.memory_upkeep().begin_batch(false);
        let result = self.run_tidy_steps_async(bot_id).await;
        let data_dir = self.store().data_dir.clone();
        self.memory_upkeep().end_batch(&data_dir, batch_id);
        result
    }

    async fn run_tidy_steps_async(self: &Arc<Self>, bot_id: &str) -> Res<()> {
        let (started, at, today, bot_name) = {
            let (generation, paused) = {
                let rt = self.upkeep_runtime();
                (rt.generation, rt.paused)
            };
            let store = self.store();
            let bot = store.bot(bot_id).map(upkeep_bot_from);
            let at = now_ms();
            let today = memory_date(at, &self.time_zone);
            if paused || !upkeep_enabled(bot.as_ref()) {
                return Ok(());
            }
            let bot_name = bot.map_or_else(|| bot_id.to_owned(), |b| b.name);
            ensure_workspace(&store.data_dir, bot_id, None)?;
            (generation, at, today, bot_name)
        };

        let organized = self.run_organize_async(bot_id).await?;

        let (pending, cancel) = {
            let (generation, paused, stop_notify) = {
                let rt = self.upkeep_runtime();
                (rt.generation, rt.paused, rt.stop_notify.clone())
            };
            let store = self.store();
            let mut host = LiveUpkeepHost::new(self, &store, generation, paused);
            let mut journal = self.memory_journal();
            let mut upkeep = self.memory_upkeep();
            let mut cx = Ctx {
                files: MemoryFiles {
                    data_dir: &store.data_dir,
                    db: Some(&store.db),
                    tz: &self.time_zone,
                },
                journal: &mut journal,
                host: &mut host,
            };
            match upkeep.tidy_main_prepare(&mut cx, bot_id, started, at, today, organized) {
                TidyMainPrepareStep::Stopped(_) => return Ok(()),
                TidyMainPrepareStep::Continue(pending) => (pending, stop_notify),
            }
        };

        let main_answer = if let Some(prompt) = pending.prompt.as_deref() {
            let answer = self
                .run_upkeep_text_call(&pending.bot_id, prompt, MODEL_TIMEOUT_MS as u64, cancel)
                .await;
            Some(answer)
        } else {
            None
        };

        let mut topics_state = {
            let (generation, paused) = {
                let rt = self.upkeep_runtime();
                (rt.generation, rt.paused)
            };
            let store = self.store();
            let mut host = LiveUpkeepHost::new(self, &store, generation, paused);
            let mut journal = self.memory_journal();
            let mut upkeep = self.memory_upkeep();
            let mut cx = Ctx {
                files: MemoryFiles {
                    data_dir: &store.data_dir,
                    db: Some(&store.db),
                    tz: &self.time_zone,
                },
                journal: &mut journal,
                host: &mut host,
            };
            match upkeep.tidy_main_apply(&mut cx, pending, &bot_name, main_answer)? {
                Ok(state) => state,
                Err(_) => return Ok(()),
            }
        };

        loop {
            let (ask, cancel) = {
                let (generation, paused, stop_notify) = {
                    let rt = self.upkeep_runtime();
                    (rt.generation, rt.paused, rt.stop_notify.clone())
                };
                let store = self.store();
                let mut host = LiveUpkeepHost::new(self, &store, generation, paused);
                let mut journal = self.memory_journal();
                let mut upkeep = self.memory_upkeep();
                let mut cx = Ctx {
                    files: MemoryFiles {
                        data_dir: &store.data_dir,
                        db: Some(&store.db),
                        tz: &self.time_zone,
                    },
                    journal: &mut journal,
                    host: &mut host,
                };
                match upkeep.tidy_next_topic(&mut cx, &mut topics_state)? {
                    TidyTopicStep::Finished => break,
                    TidyTopicStep::Ask(ask) => (ask, stop_notify),
                }
            };

            let answer = self
                .run_upkeep_text_call(
                    &topics_state.bot_id,
                    &ask.prompt,
                    ask.remaining_ms.max(1) as u64,
                    cancel,
                )
                .await;

            let stopped = {
                let (generation, paused) = {
                    let rt = self.upkeep_runtime();
                    (rt.generation, rt.paused)
                };
                let store = self.store();
                let mut host = LiveUpkeepHost::new(self, &store, generation, paused);
                let mut journal = self.memory_journal();
                let mut upkeep = self.memory_upkeep();
                let mut cx = Ctx {
                    files: MemoryFiles {
                        data_dir: &store.data_dir,
                        db: Some(&store.db),
                        tz: &self.time_zone,
                    },
                    journal: &mut journal,
                    host: &mut host,
                };
                upkeep
                    .tidy_apply_topic_answer(&mut cx, &mut topics_state, ask, answer)?
                    .is_err()
            };
            if stopped {
                return Ok(());
            }
        }

        let (generation, paused) = {
            let rt = self.upkeep_runtime();
            (rt.generation, rt.paused)
        };
        let store = self.store();
        let mut host = LiveUpkeepHost::new(self, &store, generation, paused);
        let mut journal = self.memory_journal();
        let mut upkeep = self.memory_upkeep();
        let mut cx = Ctx {
            files: MemoryFiles {
                data_dir: &store.data_dir,
                db: Some(&store.db),
                tz: &self.time_zone,
            },
            journal: &mut journal,
            host: &mut host,
        };
        let _ = upkeep.tidy_finish(&mut cx, topics_state);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use crate::config::Settings;
    use crate::routes::{Answer, Incoming};
    use crate::visibility::Viewer;

    fn owner_req<'a>(method: &'a str, path: &'a str, body: &'a [u8]) -> Incoming<'a> {
        Incoming {
            method,
            path,
            query: "",
            last_event_id: None,
            viewer: Viewer::All,
            is_admin: true,
            is_paired_session: false,
            companion: false,
            actor_key: None,
            sender: None,
            session_id: None,
            session_live: None,
            authorization: None,
            content_type: None,
            content_length: None,
            range: None,
            if_none_match: None,
            companion_device: None,
            has_origin: false,
            is_same_origin: true,
            is_service: false,
            companion_device_header: None,
            computer_secret: None,
            body,
            body_too_large: false,
        }
    }

    fn make_bot(store: &mut Store, name: &str) -> (String, String) {
        let bot = store
            .create_bot(&crate::js::obj(json!({ "name": name })), false, None)
            .unwrap();
        (
            bot["id"].as_str().unwrap().to_owned(),
            bot["threadId"].as_str().unwrap().to_owned(),
        )
    }

    fn turn(n: usize) -> CaptureTurn {
        CaptureTurn {
            person: format!("User says something substantial enough for turn {n}"),
            bot: format!("Bot answers clearly for turn {n}"),
            owner: Some(true),
            turn_id: Some(format!("turn-{n}")),
            room: None,
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("orb-upkeep-rt-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fixture_cli_path() -> PathBuf {
        let oracle = std::env::var("OMB_ORACLE_DIR").expect(
            "OMB_ORACLE_DIR must be set (source env.sh) to run memory upkeep fixture tests",
        );
        let path = PathBuf::from(oracle).join("server/testing/fake-claude-cli.ts");
        assert!(
            path.exists(),
            "missing verification fixture CLI at {}",
            path.display()
        );
        path
    }

    fn test_app(
        dir: &Path,
        extra_env: HashMap<String, String>,
        capture_quiet_ms: Option<u64>,
    ) -> Arc<App> {
        let cli = fixture_cli_path();
        let mut cfg = json!({
            "instances": {
                "claude": {
                    "driver": "claudeAgent",
                    "config": { "cli": cli.to_string_lossy() }
                }
            }
        });
        if let Some(ms) = capture_quiet_ms {
            cfg["memory"] = json!({ "captureQuietMs": ms });
        }
        std::fs::write(dir.join("config.json"), cfg.to_string()).unwrap();
        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.extend(extra_env);
        let settings = Settings::load(dir, &env).unwrap();
        App::open(settings).unwrap()
    }

    #[test]
    fn capture_buffer_flushes_at_six_turns_and_gathers_due_siblings() {
        let mut buf = CaptureBuffer::new(CAPTURE_MAX_TURNS, CAPTURE_GATHER_MS);
        // Sibling thread t2 due at t=110_000 (within 15s of t=100_000).
        assert!(matches!(
            buf.add("bot-1", "t2", turn(10), 10_000, 100_000),
            BufferAddResult::Armed { .. }
        ));
        // Far sibling thread t3 due at t=200_000 (outside 15s of t=100_000).
        assert!(matches!(
            buf.add("bot-1", "t3", turn(20), 100_000, 100_000),
            BufferAddResult::Armed { .. }
        ));
        // Other bot's thread due at t=105_000 (different bot, must not gather).
        assert!(matches!(
            buf.add("bot-2", "t4", turn(30), 5_000, 100_000),
            BufferAddResult::Armed { .. }
        ));
        for i in 1..=5 {
            assert!(matches!(
                buf.add("bot-1", "t1", turn(i), 100_000, 120_000),
                BufferAddResult::Armed { .. }
            ));
        }
        // 6th turn flushes t1 immediately and gathers t2 (due 110_000 <= 115_000).
        let BufferAddResult::Flushed(batches) = buf.add("bot-1", "t1", turn(6), 100_000, 120_000)
        else {
            panic!("expected 6th turn to flush");
        };
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].thread_id, "t1");
        assert_eq!(batches[0].turns.len(), 6);
        assert_eq!(batches[1].thread_id, "t2");
        assert_eq!(batches[1].turns.len(), 1);
        // t3 and bot-2's t4 remain buffered.
        assert_eq!(buf.size(), 2);

        // flush_thread flushes t3 only.
        let t3 = buf.flush_thread("t3", 100_000);
        assert_eq!(t3.len(), 1);
        assert_eq!(t3[0].thread_id, "t3");
        assert_eq!(buf.size(), 1);

        // drop_bot drops bot-2.
        buf.drop_bot("bot-2");
        assert_eq!(buf.size(), 0);
    }

    #[test]
    fn capture_buffer_quiet_timer_gen_prevents_stale_flush() {
        let mut buf = CaptureBuffer::new(CAPTURE_MAX_TURNS, CAPTURE_GATHER_MS);
        let BufferAddResult::Armed { timer_gen: g1, .. } =
            buf.add("bot-1", "t1", turn(1), 1_000, 10_000)
        else {
            panic!("expected armed");
        };
        let BufferAddResult::Armed { timer_gen: g2, .. } =
            buf.add("bot-1", "t1", turn(2), 5_000, 10_000)
        else {
            panic!("expected armed");
        };
        assert_ne!(g1, g2);
        // Stale timer g1 does nothing.
        assert!(buf.fire_timer("bot-1", "t1", g1, 11_000).is_empty());
        assert_eq!(buf.size(), 1);
        // Current timer g2 flushes both turns.
        let flushed = buf.fire_timer("bot-1", "t1", g2, 15_000);
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].turns.len(), 2);
        assert_eq!(buf.size(), 0);
    }

    #[tokio::test]
    async fn six_turn_capture_writes_last_capture_and_keeps_dump_untouched() {
        let dir = temp_dir("six-turn");
        let dump = dir.join("fake-claude-dump.json");
        std::fs::write(&dump, r#"{"sentinel":"unchanged"}"#).unwrap();
        let mut extra = HashMap::new();
        extra.insert(
            "FAKE_CLAUDE_DUMP".to_owned(),
            dump.to_string_lossy().into_owned(),
        );
        let app = test_app(&dir, extra, None);
        let (bot_id, thread_id) = {
            let mut store = app.store();
            make_bot(&mut store, "CaptureBot")
        };
        for i in 1..=6 {
            app.note_memory_turn(&bot_id, &thread_id, turn(i));
        }
        app.memory_upkeep_idle().await;

        // memory-upkeep.json exists with mode 0600 and lastCapture report.
        let upkeep_path = dir.join("memory-upkeep.json");
        assert!(upkeep_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&upkeep_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&upkeep_path).unwrap()).unwrap();
        let cap = &parsed["bots"][&bot_id]["lastCapture"];
        assert_eq!(cap["added"], 0);
        assert_eq!(cap["topics"], 0);
        assert_eq!(cap["aboutMe"], 0);
        assert_eq!(cap["organized"], 0);
        assert!(cap["at"].as_i64().is_some());

        // GET /api/bots/{id}/memory/upkeep surfaces lastCapture.
        let path = format!("/api/bots/{bot_id}/memory/upkeep");
        let Answer::Json(status, raw) = app.handle(owner_req("GET", &path, &[])).await else {
            panic!("expected Json reply");
        };
        assert_eq!(status, 200);
        let body: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(body["enabled"], true);
        assert_eq!(body["lastCapture"]["added"], 0);
        assert_eq!(body["lastCapture"]["organized"], 0);

        // fake-claude-cli upkeep call must NOT overwrite FAKE_CLAUDE_DUMP.
        assert_eq!(
            std::fs::read_to_string(&dump).unwrap(),
            r#"{"sentinel":"unchanged"}"#
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_saves_pending_and_start_restores_and_removes_pending_file() {
        let dir = temp_dir("pending-roundtrip");
        let app1 = test_app(&dir, HashMap::new(), None);
        let (bot_id, thread_id) = {
            let mut store = app1.store();
            let (bot_id, thread_id) = make_bot(&mut store, "PendingBot");
            store
                .append_message(
                    &thread_id,
                    crate::js::obj(json!({
                        "id": "m-u1",
                        "role": "user",
                        "kind": "text",
                        "text": "I prefer concise status reports in Korean.",
                        "createdAt": 1790000001000_i64,
                    })),
                )
                .unwrap();
            store
                .append_message(
                    &thread_id,
                    crate::js::obj(json!({
                        "id": "m-b1",
                        "role": "bot",
                        "kind": "text",
                        "turnId": "turn-restore-1",
                        "text": "Got it, I will write concise status reports in Korean.",
                        "createdAt": 1790000002000_i64,
                    })),
                )
                .unwrap();
            (bot_id, thread_id)
        };
        app1.note_memory_turn(
            &bot_id,
            &thread_id,
            CaptureTurn {
                person: "I prefer concise status reports in Korean.".to_owned(),
                bot: "Got it, I will write concise status reports in Korean.".to_owned(),
                owner: Some(true),
                turn_id: Some("turn-restore-1".to_owned()),
                room: None,
            },
        );
        assert_eq!(app1.upkeep_buffer_size(), 1);
        app1.stop_memory_upkeep();

        let pending_path = dir.join("memory-capture-pending.json");
        assert!(pending_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&pending_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&pending_path).unwrap()).unwrap();
        assert_eq!(saved["batches"][0]["botId"], bot_id);
        assert_eq!(saved["batches"][0]["threadId"], thread_id);
        assert_eq!(saved["batches"][0]["turnIds"], json!(["turn-restore-1"]));
        drop(app1);

        // Next boot: start_memory_upkeep reads and deletes memory-capture-pending.json,
        // restoring the turn into the buffer; flushing triggers capture.
        let app2 = test_app(&dir, HashMap::new(), None);
        app2.start_memory_upkeep();
        assert!(!pending_path.exists());
        assert_eq!(app2.upkeep_buffer_size(), 1);
        app2.flush_memory_thread(&thread_id);
        app2.memory_upkeep_idle().await;
        assert!(dir.join("memory-upkeep.json").exists());
        app2.stop_memory_upkeep();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pause_defers_capture_until_resume_and_patch_drops_bot() {
        let dir = temp_dir("pause-drop");
        let app = test_app(&dir, HashMap::new(), None);
        let (bot_a, thread_a, bot_b, thread_b) = {
            let mut store = app.store();
            let (a_id, a_th) = make_bot(&mut store, "PauseBot");
            let (b_id, b_th) = make_bot(&mut store, "DropBot");
            (a_id, a_th, b_id, b_th)
        };

        // Pause before flushing bot_a -> stays queued, nothing written yet.
        app.pause_memory_upkeep();
        app.note_memory_turn(&bot_a, &thread_a, turn(1));
        app.flush_memory_thread(&thread_a);
        app.memory_upkeep_idle().await;
        assert!(!dir.join("memory-upkeep.json").exists());

        // Buffer a turn on bot_b, then PATCH memoryUpkeep=false -> dropped before resume.
        app.note_memory_turn(&bot_b, &thread_b, turn(2));
        assert_eq!(app.upkeep_buffer_size(), 1);
        let patch_path = format!("/api/bots/{bot_b}");
        let Answer::Json(patch_status, _) = app
            .handle(owner_req(
                "PATCH",
                &patch_path,
                br#"{"memoryUpkeep":false}"#,
            ))
            .await
        else {
            panic!("expected Json reply");
        };
        assert_eq!(patch_status, 200);
        assert_eq!(app.upkeep_buffer_size(), 0);

        // Resume -> bot_a's queued capture runs, bot_b has no entry.
        app.resume_memory_upkeep();
        app.memory_upkeep_idle().await;
        let upkeep: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("memory-upkeep.json")).unwrap())
                .unwrap();
        assert!(upkeep["bots"].get(&bot_a).is_some());
        assert!(upkeep["bots"].get(&bot_b).is_none());

        // Trivial turn (< 24 bytes on both sides) is dropped without calling the engine.
        app.note_memory_turn(
            &bot_a,
            &thread_a,
            CaptureTurn {
                person: "ok".to_owned(),
                bot: "sure".to_owned(),
                owner: Some(true),
                turn_id: Some("trivial-1".to_owned()),
                room: None,
            },
        );
        let before_at = upkeep["bots"][&bot_a]["lastCapture"]["at"]
            .as_i64()
            .unwrap();
        app.flush_memory_thread(&thread_a);
        app.memory_upkeep_idle().await;
        let upkeep_after: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("memory-upkeep.json")).unwrap())
                .unwrap();
        assert_eq!(
            upkeep_after["bots"][&bot_a]["lastCapture"]["at"]
                .as_i64()
                .unwrap(),
            before_at
        );

        app.stop_memory_upkeep();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn scripted_capture_files_memory_and_about_me_and_delete_bot_forgets() {
        let dir = temp_dir("scripted-capture");
        let routes_file = dir.join("fake-text-routes.json");
        let capture_reply = serde_json::to_string(&json!([
            {
                "text": "The user prefers dark mode in editors",
                "kind": "preference",
                "aboutUser": true,
                "evidence": "I prefer dark mode in editors"
            }
        ]))
        .unwrap();
        std::fs::write(
            &routes_file,
            json!({
                "CAPTURE step of a memory system": capture_reply,
                "ORGANIZE step of a memory system": "[]"
            })
            .to_string(),
        )
        .unwrap();
        let mut extra = HashMap::new();
        extra.insert(
            "FAKE_CLAUDE_TEXT_ROUTES".to_owned(),
            routes_file.to_string_lossy().into_owned(),
        );
        let app = test_app(&dir, extra, Some(1_000));
        let mut events = app.hub.subscribe(
            None,
            None,
            openmausbot_runtime::hub::ClientOptions::default(),
        );
        let (bot_id, thread_id) = {
            let mut store = app.store();
            make_bot(&mut store, "LearnerBot")
        };
        app.note_memory_turn(
            &bot_id,
            &thread_id,
            CaptureTurn {
                person: "I prefer dark mode in editors for all projects.".to_owned(),
                bot: "Noted, dark mode in editors!".to_owned(),
                owner: Some(true),
                turn_id: Some("turn-learn-1".to_owned()),
                room: None,
            },
        );
        app.flush_memory_thread(&thread_id);
        app.memory_upkeep_idle().await;

        // #3: learn_about_me broadcasts a `{ kind: "config", profile: { aboutMe: ... } }` event.
        use futures_util::StreamExt;
        let mut saw_config_event = false;
        while let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(50), events.next()).await
        {
            if frame.contains(r#""kind":"config""#)
                && frame.contains("The user prefers dark mode in editors")
            {
                saw_config_event = true;
                break;
            }
        }
        assert!(
            saw_config_event,
            "expected {{kind:\"config\"}} SSE event after learning an About-me fact"
        );

        // #4: upkeep model call appends a usage row under usage/<YYYY-MM>.jsonl (0700/0600).
        let usage_file = crate::usage_ledger::usage_file_for(&dir, now_ms());
        assert!(
            usage_file.exists(),
            "expected usage ledger row at {}",
            usage_file.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&usage_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let usage_lines: Vec<Value> = std::fs::read_to_string(&usage_file)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(!usage_lines.is_empty());
        assert_eq!(usage_lines[0]["botId"], bot_id);
        assert!(
            usage_lines[0]["threadId"]
                .as_str()
                .unwrap()
                .starts_with("memory-")
        );
        assert_eq!(usage_lines[0]["driverKind"], "claudeAgent");
        assert_eq!(
            usage_lines[0]["trigger"],
            json!({ "kind": "bot", "botId": bot_id })
        );

        let upkeep: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("memory-upkeep.json")).unwrap())
                .unwrap();
        assert_eq!(upkeep["bots"][&bot_id]["lastCapture"]["added"], 1);
        assert_eq!(upkeep["bots"][&bot_id]["lastCapture"]["aboutMe"], 1);
        let mem = std::fs::read_to_string(dir.join("workspaces").join(&bot_id).join("MEMORY.md"))
            .unwrap();
        assert!(mem.contains("The user prefers dark mode in editors"));
        assert!(
            app.about_me()
                .contains("The user prefers dark mode in editors")
        );
        assert!(dir.join("profile-learned.json").exists());

        // PATCH validation for memoryUpkeep & memoryEnabled.
        let bot_path = format!("/api/bots/{bot_id}");
        let Answer::Json(bad_upkeep, _) = app
            .handle(owner_req("PATCH", &bot_path, br#"{"memoryUpkeep":"yes"}"#))
            .await
        else {
            panic!("expected Json reply");
        };
        assert_eq!(bad_upkeep, 400);
        let Answer::Json(bad_mem, _) = app
            .handle(owner_req("PATCH", &bot_path, br#"{"memoryEnabled":1}"#))
            .await
        else {
            panic!("expected Json reply");
        };
        assert_eq!(bad_mem, 400);

        // DELETE /api/bots/{id} clears memory-upkeep entry, pending turns, and workspace.
        let Answer::Json(del_status, _) = app.handle(owner_req("DELETE", &bot_path, &[])).await
        else {
            panic!("expected Json reply");
        };
        assert_eq!(del_status, 200);
        let upkeep_after: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("memory-upkeep.json")).unwrap())
                .unwrap();
        assert!(upkeep_after["bots"].get(&bot_id).is_none());

        app.stop_memory_upkeep();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quiet_timer_and_scheduled_tick_run_automatically() {
        let dir = temp_dir("quiet-and-tick");
        let app = test_app(&dir, HashMap::new(), Some(1_000));
        let (bot_id, thread_id) = {
            let mut store = app.store();
            make_bot(&mut store, "TimerBot")
        };
        app.note_memory_turn(&bot_id, &thread_id, turn(1));
        assert_eq!(app.upkeep_buffer_size(), 1);
        tokio::time::sleep(Duration::from_millis(1_150)).await;
        app.memory_upkeep_idle().await;
        assert_eq!(app.upkeep_buffer_size(), 0);

        let upkeep: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("memory-upkeep.json")).unwrap())
                .unwrap();
        assert!(upkeep["bots"][&bot_id].get("lastCapture").is_some());

        // #6: Start scheduled tick anchored to start time (first=20ms, interval=60ms).
        app.start_memory_upkeep_with_timings(20, 60);
        tokio::time::sleep(Duration::from_millis(100)).await;
        app.memory_upkeep_idle().await;
        app.stop_memory_upkeep();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn deleted_thread_still_captures_buffered_turns() {
        let dir = temp_dir("deleted-thread");
        let routes_file = dir.join("fake-text-routes.json");
        let capture_reply = serde_json::to_string(&json!([
            {
                "text": "The deployment uses blue-green rollouts",
                "kind": "fact",
                "evidence": "We use blue-green rollouts for deployment"
            }
        ]))
        .unwrap();
        std::fs::write(
            &routes_file,
            json!({
                "CAPTURE step of a memory system": capture_reply,
                "ORGANIZE step of a memory system": "[]"
            })
            .to_string(),
        )
        .unwrap();
        let mut extra = HashMap::new();
        extra.insert(
            "FAKE_CLAUDE_TEXT_ROUTES".to_owned(),
            routes_file.to_string_lossy().into_owned(),
        );
        let app = test_app(&dir, extra, Some(60_000));
        let (bot_id, side_thread) = {
            let mut store = app.store();
            let (bot_id, _) = make_bot(&mut store, "DeleteThreadBot");
            let task = store
                .create_task(&bot_id, Some("Temporary chat"), false, None)
                .unwrap()
                .unwrap();
            (bot_id, task["threadId"].as_str().unwrap().to_owned())
        };
        app.note_memory_turn(
            &bot_id,
            &side_thread,
            CaptureTurn {
                person: "We use blue-green rollouts for deployment.".to_owned(),
                bot: "Understood, blue-green rollouts.".to_owned(),
                owner: Some(true),
                turn_id: Some("turn-del-1".to_owned()),
                room: None,
            },
        );
        // Delete the thread before flushing the buffered turn (#1).
        {
            let mut store = app.store();
            let deleted = store
                .delete_tasks(&bot_id, std::slice::from_ref(&side_thread))
                .unwrap()
                .unwrap();
            assert!(!deleted.deleted.is_empty());
        }
        app.flush_memory_thread(&side_thread);
        app.memory_upkeep_idle().await;

        let mem = std::fs::read_to_string(dir.join("workspaces").join(&bot_id).join("MEMORY.md"))
            .unwrap();
        assert!(
            mem.contains("blue-green rollouts"),
            "deleted thread's buffered turn must still be captured, got: {mem}"
        );
        app.stop_memory_upkeep();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn upkeep_call_refused_when_usage_cap_reached() {
        let dir = temp_dir("usage-cap-refuse");
        let routes_file = dir.join("fake-text-routes.json");
        let capture_reply = serde_json::to_string(&json!([
            {
                "text": "Should never be written while capped",
                "kind": "fact",
                "evidence": "Should never be written while capped"
            }
        ]))
        .unwrap();
        std::fs::write(
            &routes_file,
            json!({
                "CAPTURE step of a memory system": capture_reply,
                "ORGANIZE step of a memory system": "[]"
            })
            .to_string(),
        )
        .unwrap();
        let mut extra = HashMap::new();
        extra.insert(
            "FAKE_CLAUDE_TEXT_ROUTES".to_owned(),
            routes_file.to_string_lossy().into_owned(),
        );
        let app = test_app(&dir, extra, Some(60_000));
        let (bot_id, thread_id) = {
            let mut store = app.store();
            make_bot(&mut store, "CappedBot")
        };

        // Configure `usageCaps: { stops: "everything", server: { dailyTokens: 10 } }` and seed usage >= 10.
        let mut cfg = app.live_config_json();
        cfg["usageCaps"] = json!({
            "stops": "everything",
            "server": { "dailyTokens": 10 }
        });
        std::fs::write(dir.join("config.json"), cfg.to_string()).unwrap();
        crate::usage_ledger::append_usage_row(
            &dir,
            &crate::usage_ledger::UsageRowInput {
                bot_id: bot_id.clone(),
                bot_name: "CappedBot".into(),
                section: None,
                thread_id: "seed-turn".into(),
                instance_id: "claude".into(),
                driver_kind: "claudeAgent".into(),
                model: "claude-haiku-5-5".into(),
                input: 10,
                output: 5,
                cached_input: None,
                cost_usd: Some(0.01),
                trigger_bot_id: bot_id.clone(),
                at_ms: now_ms(),
            },
        )
        .unwrap();
        let usage_file = crate::usage_ledger::usage_file_for(&dir, now_ms());
        let lines_before = std::fs::read_to_string(&usage_file)
            .unwrap()
            .lines()
            .count();

        app.note_memory_turn(&bot_id, &thread_id, turn(1));
        app.flush_memory_thread(&thread_id);
        app.memory_upkeep_idle().await;

        let lines_after = std::fs::read_to_string(&usage_file)
            .unwrap()
            .lines()
            .count();
        assert_eq!(
            lines_before, lines_after,
            "capped upkeep must not run model call or append usage"
        );
        let mem = std::fs::read_to_string(dir.join("workspaces").join(&bot_id).join("MEMORY.md"))
            .unwrap_or_default();
        assert!(
            !mem.contains("Should never be written while capped"),
            "capped upkeep must not write captured memory, got: {mem}"
        );

        app.stop_memory_upkeep();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn capture_quiet_ms_reads_live_config_on_every_turn() {
        let dir = temp_dir("live-quiet-ms");
        // Start with default 120s captureQuietMs (no memory block in config.json).
        let app = test_app(&dir, HashMap::new(), None);
        assert_eq!(
            app.capture_quiet_ms(),
            crate::config::DEFAULT_CAPTURE_QUIET_MS
        );

        // Update config.json after startup to captureQuietMs = 1000ms (#7).
        let mut cfg = app.live_config_json();
        cfg["memory"] = json!({ "captureQuietMs": 1_000 });
        std::fs::write(dir.join("config.json"), cfg.to_string()).unwrap();
        assert_eq!(app.capture_quiet_ms(), 1_000);

        let (bot_id, thread_id) = {
            let mut store = app.store();
            make_bot(&mut store, "LiveQuietBot")
        };
        app.note_memory_turn(&bot_id, &thread_id, turn(1));
        assert_eq!(app.upkeep_buffer_size(), 1);
        tokio::time::sleep(Duration::from_millis(1_150)).await;
        app.memory_upkeep_idle().await;
        assert_eq!(
            app.upkeep_buffer_size(),
            0,
            "turn buffered after config.json update must use live captureQuietMs=1000ms"
        );
        app.stop_memory_upkeep();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
