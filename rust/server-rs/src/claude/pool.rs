use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};

use crate::launch::CliProbe;

use super::broker::{AskBehavior, PermissionBroker};
use super::frames::CliFrame;
use super::session::{CLI_KILL_GRACE, LiveSession, probe_cli_uncached};
use super::temp::remove_private_temp_dir;
use super::{StopSignal, TurnLaunch};

/// `sessionIdlePolicy("CLAUDE")` and `idleEngineCap`: how long an idle process is kept, and how many.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdlePolicy {
    pub idle: Duration,
    pub most: usize,
}

/// `setTimeout` treats anything above 2^31-1 ms as 1 ms.
const MAX_TIMER_MS: f64 = 2_147_483_647.0;
const DEFAULT_IDLE_MS: u64 = 10 * 60_000;
const SMALL_BOX_BYTES: u64 = 3 * 1024 * 1024 * 1024 / 2;
const SMALL_BOX_IDLE_MS: u64 = 150_000;
const MINIMUM_IDLE_MS: u64 = 10_000;
const GB: u64 = 1024 * 1024 * 1024;

impl IdlePolicy {
    /// `env`: the place's environment. `box_bytes`: the memory this server may use.
    pub fn from_env(env: &HashMap<String, String>, box_bytes: u64) -> Self {
        // `usableMilliseconds`: `Number(raw)`, finite, above zero and no more than a timer takes.
        let usable = |names: [&str; 2]| {
            names
                .iter()
                .find_map(|name| env.get(*name))
                .and_then(|raw| openmausbot_runtime::js::to_number(raw))
                .filter(|ms| ms.is_finite() && *ms > 0.0 && *ms <= MAX_TIMER_MS)
        };
        let minimum = usable(["OMB_CLAUDE_SESSION_IDLE_MIN_MS", "OMB_SESSION_IDLE_MIN_MS"])
            .map_or(MINIMUM_IDLE_MS as f64, |ms| ms.max(MINIMUM_IDLE_MS as f64));
        let small = box_bytes <= SMALL_BOX_BYTES;
        let configured =
            usable(["OMB_CLAUDE_SESSION_IDLE_MS", "OMB_SESSION_IDLE_MS"]).unwrap_or(if small {
                SMALL_BOX_IDLE_MS
            } else {
                DEFAULT_IDLE_MS
            }
                as f64);
        let most = env
            .get("OMB_IDLE_ENGINES_MAX")
            .and_then(|raw| openmausbot_runtime::js::to_number(raw))
            .filter(|n| n.fract() == 0.0 && *n >= 1.0)
            .map_or_else(
                || {
                    if small {
                        2
                    } else {
                        usize::try_from(box_bytes / (2 * GB)).map_or(8, |n| n.clamp(4, 8))
                    }
                },
                |n| n as usize,
            );
        Self {
            idle: Duration::from_secs_f64(minimum.max(configured) / 1000.0),
            most,
        }
    }
}

/// The machine's memory (`os.totalmem()`); a cgroup's limit below it is not read yet. Unknown reads
/// as a large machine, which keeps the default idle time and the largest cap.
pub fn box_memory_bytes() -> u64 {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.memsize"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(u64::MAX)
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("MemTotal:"))
                    .and_then(|rest| rest.trim().strip_suffix("kB"))
                    .and_then(|kib| kib.trim().parse::<u64>().ok())
            })
            .map_or(u64::MAX, |kib| kib.saturating_mul(1024))
    }
}

struct Kept {
    session: LiveSession,
    /// Which stay this is: an idle timer closes only the stay it was armed for.
    stay: u64,
    since: Instant,
    /// Marked by [`SessionPool::retire`] (`revokeInternalCapabilitiesForThread`, ADR-027 / ADR-036):
    /// the paused CLI process stays parked until the next turn replaces it (or idle timeout / cap /
    /// shutdown closes it), matching the original's `sessionCredentials.delete(threadId)` -> lazy
    /// `argsKey` mismatch without eagerly unlinking its paused `perm-*.sock`.
    retired: bool,
}

struct SteerRequest {
    prompt: String,
    uuid: String,
    reply: oneshot::Sender<bool>,
}

/// The processes kept between turns, by thread (`sessions` in `server/drivers/claude.ts`).
pub struct SessionPool {
    /// Where `claude-cost-history.json` is kept.
    data_dir: PathBuf,
    policy: IdlePolicy,
    idle: Mutex<HashMap<String, Kept>>,
    stays: AtomicU64,
    /// Cached `--version` / `--help` probe per `(cli, PATH)`.
    cli_probes: Mutex<HashMap<(PathBuf, Option<String>), CliProbe>>,
    /// In-flight turn stop signals, private temp dirs (`omb-system-*`, `omb-mcp-*`), live
    /// permission brokers (`perm-*.sock`), and live stdin steer channels so `close_all()` and
    /// `steer()` can coordinate safely (`server/drivers/claude.ts:1849-1868, 2060-2066`).
    active_stops: Mutex<HashMap<u64, Arc<StopSignal>>>,
    active_temp_dirs: Mutex<HashSet<PathBuf>>,
    active_brokers: Mutex<HashMap<String, (u64, Arc<PermissionBroker>)>>,
    active_steers: Mutex<HashMap<String, (u64, mpsc::UnboundedSender<SteerRequest>)>>,
    active_seq: AtomicU64,
}

struct ActiveTurnGuard<'a> {
    pool: &'a SessionPool,
    thread_id: String,
    token: u64,
    temp_dirs: Vec<PathBuf>,
    has_broker: bool,
    has_steer: bool,
}

impl<'a> ActiveTurnGuard<'a> {
    fn new(pool: &'a SessionPool, thread_id: &str, stop: Arc<StopSignal>) -> Self {
        let token = pool.active_seq.fetch_add(1, Ordering::Relaxed);
        pool.active_stops
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(token, stop);
        Self {
            pool,
            thread_id: thread_id.to_owned(),
            token,
            temp_dirs: Vec::new(),
            has_broker: false,
            has_steer: false,
        }
    }

    fn track_steer(&mut self, steer: Option<mpsc::UnboundedSender<SteerRequest>>) {
        let mut active = self
            .pool
            .active_steers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match steer {
            Some(tx) => {
                active.insert(self.thread_id.clone(), (self.token, tx));
                self.has_steer = true;
            }
            None => {
                if self.has_steer
                    && active
                        .get(&self.thread_id)
                        .is_some_and(|(tok, _)| *tok == self.token)
                {
                    active.remove(&self.thread_id);
                }
                self.has_steer = false;
            }
        }
    }

    fn track_broker(&mut self, broker: Option<Arc<PermissionBroker>>) {
        let mut active = self
            .pool
            .active_brokers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match broker {
            Some(broker) => {
                active.insert(self.thread_id.clone(), (self.token, broker));
                self.has_broker = true;
            }
            None => {
                if self.has_broker
                    && active
                        .get(&self.thread_id)
                        .is_some_and(|(tok, _)| *tok == self.token)
                {
                    active.remove(&self.thread_id);
                }
                self.has_broker = false;
            }
        }
    }

    fn track_temp_dirs(&mut self, dirs: Vec<PathBuf>) {
        if !self.temp_dirs.is_empty() {
            let mut active = self
                .pool
                .active_temp_dirs
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for prev in self.temp_dirs.drain(..) {
                active.remove(&prev);
            }
        }
        if !dirs.is_empty() {
            let mut active = self
                .pool
                .active_temp_dirs
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for dir in &dirs {
                active.insert(dir.clone());
            }
            self.temp_dirs = dirs;
        }
    }

    fn clear_tracked(&mut self) {
        self.track_steer(None);
        self.track_temp_dirs(Vec::new());
        self.track_broker(None);
    }
}

impl Drop for ActiveTurnGuard<'_> {
    fn drop(&mut self) {
        self.clear_tracked();
        self.pool
            .active_stops
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.token);
    }
}

impl SessionPool {
    pub fn new(data_dir: &Path, policy: IdlePolicy) -> Arc<Self> {
        Arc::new(Self {
            data_dir: data_dir.to_path_buf(),
            policy,
            idle: Mutex::new(HashMap::new()),
            stays: AtomicU64::new(0),
            cli_probes: Mutex::new(HashMap::new()),
            active_stops: Mutex::new(HashMap::new()),
            active_temp_dirs: Mutex::new(HashSet::new()),
            active_brokers: Mutex::new(HashMap::new()),
            active_steers: Mutex::new(HashMap::new()),
            active_seq: AtomicU64::new(0),
        })
    }

    /// Writes a live follow-up user message (`{"type":"user","message":...,"uuid":...}`) to the
    /// stdin of `thread_id`'s currently running CLI session (`steer` in
    /// `server/drivers/claude.ts:1849-1868`). Returns `true` if flushed to the live CLI's stdin,
    /// `false` if no turn is active or the write failed.
    pub async fn steer(&self, thread_id: &str, prompt: &str) -> bool {
        let tx = self
            .active_steers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(thread_id)
            .map(|(_, tx)| tx.clone());
        let Some(tx) = tx else {
            return false;
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        let req = SteerRequest {
            prompt: prompt.to_owned(),
            uuid: crate::js::new_id(),
            reply: reply_tx,
        };
        if tx.send(req).is_err() {
            return false;
        }
        reply_rx.await.unwrap_or(false)
    }

    /// Delivers a person's answer to a live pending ask on `thread_id`'s permission/question
    /// broker (`respondToRequest` in `server/drivers/claude.ts:2017-2026`). Waits for `turn.rs`
    /// to broadcast `request.resolved` and update the card before returning so SSE ordering
    /// matches the original synchronously.
    pub async fn respond_to_request(
        &self,
        thread_id: &str,
        request_id: &str,
        behavior: AskBehavior,
        message: Option<&str>,
        always: bool,
    ) -> &'static str {
        let broker = self
            .active_brokers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(thread_id)
            .map(|(_, broker)| Arc::clone(broker));
        let Some(broker) = broker else {
            return "unavailable";
        };
        let Some(ack_rx) = broker.answer(request_id, behavior, message, always) else {
            return "unavailable";
        };
        let _ = tokio::time::timeout(Duration::from_secs(5), ack_rx).await;
        match behavior {
            AskBehavior::Allow if always => "allowed-session",
            AskBehavior::Allow => "allowed-once",
            AskBehavior::Deny => "denied",
            AskBehavior::Answer => "answered",
        }
    }

    pub(super) async fn probe_cli(&self, cli: &Path, env: &HashMap<String, String>) -> CliProbe {
        let key = (cli.to_path_buf(), env.get("PATH").cloned());
        if let Some(cached) = self
            .cli_probes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned()
        {
            return cached;
        }
        let probed = probe_cli_uncached(cli, env).await;
        self.cli_probes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, probed.clone());
        probed
    }

    fn take(&self, thread_id: &str) -> Option<(LiveSession, bool)> {
        self.idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(thread_id)
            .map(|kept| (kept.session, kept.retired))
    }

    /// `armIdleClose` and `keepWarm`: the process waits for the thread's next turn, until the idle
    /// time passes or more are idle than the place keeps (the one idle longest closes first).
    fn keep(self: &Arc<Self>, thread_id: &str, session: LiveSession) {
        let stay = self.stays.fetch_add(1, Ordering::Relaxed);
        let closed: Vec<LiveSession> = {
            let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
            let replaced = idle.insert(
                thread_id.to_owned(),
                Kept {
                    session,
                    stay,
                    since: Instant::now(),
                    retired: false,
                },
            );
            let mut closed: Vec<LiveSession> =
                replaced.map(|kept| kept.session).into_iter().collect();
            while idle.len() > self.policy.most.max(1) {
                let Some(oldest) = idle
                    .iter()
                    .filter(|(id, _)| id.as_str() != thread_id)
                    .min_by_key(|(_, kept)| kept.since)
                    .map(|(id, _)| id.clone())
                else {
                    break;
                };
                closed.extend(idle.remove(&oldest).map(|kept| kept.session));
            }
            closed
        };
        for session in closed {
            session.close();
        }
        let (pool, thread_id, wait) = (Arc::clone(self), thread_id.to_owned(), self.policy.idle);
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            let expired = {
                let mut idle = pool.idle.lock().unwrap_or_else(PoisonError::into_inner);
                match idle.get(&thread_id) {
                    Some(kept) if kept.stay == stay => idle.remove(&thread_id),
                    _ => None,
                }
            };
            if let Some(kept) = expired {
                kept.session.close();
            }
        });
    }

    /// How many processes wait for a next turn.
    pub fn kept(&self) -> usize {
        self.idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Whether a warm idle CLI process is currently kept for `thread_id`.
    pub fn has_idle_session(&self, thread_id: &str) -> bool {
        self.idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(thread_id)
    }

    /// `revokeInternalCapabilitiesForThread` (`server/index.ts:1717-1720`):
    /// in the original, `interruptDirectThread` (even on an idle thread, `server/index.ts:2241`)
    /// and thread/bot deletion (`server/routes/tasks.ts:113`, `server/index.ts:9021`) clear
    /// `sessionCredentials.delete(threadId)` without calling `closeSession`. The paused idle CLI
    /// (and its paused `perm-*.sock`) stays parked until idle timeout / `idleEngineCap` / shutdown,
    /// and if a next turn runs on that thread, fresh random bearers for `agents`, `phone`, and
    /// `data` change `mcpServers` in `argsKey` (`server/drivers/claude.ts:1198,1217,1245`),
    /// closing the old CLI right before launching a fresh process. Because B2-2 only mounts `ogb`
    /// (deterministic socket path, no per-session bearer), marking the kept stay `retired = true`
    /// preserves BOTH exact next-turn relaunch parity (`bot-read-probe`) AND exact idle
    /// `perm-*.sock` lifecycle parity (`main`, `hold`) until B2-3 mounts the first token-bearing
    /// MCP server (`data`/`phone`) (ADR-027, ADR-036).
    pub fn retire(&self, thread_id: &str) {
        if let Some(kept) = self
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(thread_id)
        {
            kept.retired = true;
        }
    }

    /// Closes and removes any kept idle session for `thread_id` (`closeSession`,
    /// `server/drivers/claude.ts:914, 1412`), e.g. after `auth_required` or `update_required`
    /// so the next turn launches a fresh CLI process.
    pub fn close_session(&self, thread_id: &str) {
        if let Some((session, _)) = self.take(thread_id) {
            session.close();
        }
    }

    /// The server is stopping: every active and kept process is closed, every broker socket is
    /// unlinked, and every temp dir removed (`server/drivers/claude.ts:2060-2066`).
    pub fn close_all(&self) {
        self.active_steers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        let brokers: Vec<Arc<PermissionBroker>> = self
            .active_brokers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .map(|(_, (_, broker))| broker)
            .collect();
        for broker in brokers {
            broker.close();
        }
        let stops: Vec<Arc<StopSignal>> = self
            .active_stops
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .map(|(_, stop)| stop)
            .collect();
        for stop in stops {
            stop.request();
        }
        let dirs: Vec<PathBuf> = self
            .active_temp_dirs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .collect();
        for dir in dirs {
            let _ = remove_private_temp_dir(&dir);
        }
        let mut all: Vec<Kept> = self
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .map(|(_, kept)| kept)
            .collect();
        // End stdin on every kept engine first (`stopEngineTrees`, `server/engine-stop.ts:11-21`),
        // then wait up to ENGINE_EOF_GRACE_MS (500 ms) for clean EOF exit before killing stragglers.
        for kept in &mut all {
            kept.session.close_broker();
            kept.session.clear_temp_dirs();
            drop(kept.session.stdin.take());
        }
        if !all.is_empty() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
            while std::time::Instant::now() < deadline {
                let mut any_alive = false;
                for kept in &mut all {
                    if matches!(kept.session.child.try_wait(), Ok(None)) {
                        any_alive = true;
                    }
                }
                if !any_alive {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            for kept in &mut all {
                kept.session.kill_tree_sync(CLI_KILL_GRACE);
            }
        }
    }

    /// Runs one turn of `thread_id`, sending its frames to `frames` and always ending with `Ended`.
    /// The thread's kept process takes it when it still serves; otherwise a new one is started. The
    /// process is kept again before the turn's `result` is passed on, so the next turn finds it.
    pub async fn run_turn(
        self: &Arc<Self>,
        thread_id: &str,
        launch: TurnLaunch,
        frames: mpsc::UnboundedSender<CliFrame>,
        stop: Arc<StopSignal>,
    ) {
        let error = self
            .converse(thread_id, &launch, &frames, &stop)
            .await
            .err();
        let _ = frames.send(CliFrame::Ended { error });
    }

    async fn converse(
        self: &Arc<Self>,
        thread_id: &str,
        launch: &TurnLaunch,
        frames: &mpsc::UnboundedSender<CliFrame>,
        stop: &Arc<StopSignal>,
    ) -> Result<(), String> {
        let mut active_guard = ActiveTurnGuard::new(self, thread_id, Arc::clone(stop));
        if stop.requested() {
            return Err("interrupted".to_owned());
        }
        let probe_env =
            crate::launch::claude_turn_environment(&launch.instance.env, &HashMap::new());
        let probe = self.probe_cli(&launch.instance.cli, &probe_env).await;
        if stop.requested() {
            return Err("interrupted".to_owned());
        }
        if let Some(hooks) = &launch.hooks {
            crate::hooks::write_hook_token_if_changed(&hooks.token_file, &hooks.token)?;
        }
        let prepared = launch.prepare(&probe, &self.data_dir);
        let kept = match self.take(thread_id) {
            Some((mut session, retired)) => {
                if !retired && session.serves(launch, &prepared) {
                    Some(session)
                } else {
                    // The old process ends before the new one starts, so two never share the
                    // session or its `perm-*.sock` (`server/drivers/claude.ts:920, 1245`).
                    session.close();
                    None
                }
            }
            None => None,
        };
        let reused = kept.is_some();
        let mut session = match kept {
            Some(kept) => {
                if let Some(broker) = &kept.broker {
                    broker.resume();
                }
                kept
            }
            None => LiveSession::start(launch, &probe, &prepared, &self.data_dir).await?,
        };
        active_guard.track_temp_dirs(session.tracked_temp_dirs());
        active_guard.track_broker(session.broker.clone());
        let launch_message = |launch: &TurnLaunch| {
            if !crate::js::trim(&launch.system_volatile).is_empty() {
                crate::prompt::with_volatile_note(&launch.prompt, &launch.system_volatile, true)
            } else {
                launch.prompt.clone()
            }
        };
        let first_message = if reused {
            let same = !launch.mention_turn
                && (session.volatile.as_deref() == Some(launch.system_volatile.as_str())
                    || (session.volatile.is_none()
                        && crate::js::trim(&launch.system_volatile).is_empty()));
            let body = if same {
                launch.prompt.clone()
            } else {
                crate::prompt::with_volatile_note(
                    &launch.prompt,
                    &launch.system_volatile,
                    session.volatile.is_none(),
                )
            };
            let msg =
                crate::roster::with_roster_note(&body, &launch.system_roster, &session.roster_now);
            session.volatile = Some(launch.system_volatile.clone());
            session.roster_now = launch.system_roster.clone();
            msg
        } else {
            launch_message(launch)
        };
        if let Err(error) = session.say(&first_message).await {
            if !reused {
                // Site 1/4: stdin write failure settles and closes (`server/drivers/claude.ts:1405, 1842-1843`).
                session.close_broker();
                while let Ok(bf) = session.broker_frames.try_recv() {
                    let _ = frames.send(bf);
                }
                session.clear_temp_dirs();
                active_guard.clear_tracked();
                session.close();
                return Err(error);
            }
            // A kept process can end just as the next turn is written: the turn resumes in a new one.
            session.close();
            session = LiveSession::start(launch, &probe, &prepared, &self.data_dir).await?;
            active_guard.track_temp_dirs(session.tracked_temp_dirs());
            active_guard.track_broker(session.broker.clone());
            if let Err(say_err) = session.say(&launch_message(launch)).await {
                session.close_broker();
                while let Ok(bf) = session.broker_frames.try_recv() {
                    let _ = frames.send(bf);
                }
                session.clear_temp_dirs();
                active_guard.clear_tracked();
                session.close();
                return Err(say_err);
            }
        }
        let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<SteerRequest>();
        active_guard.track_steer(Some(steer_tx));
        loop {
            let frame = tokio::select! {
                biased;
                () = stop.wait() => {
                    // The person stopped the turn: retire steering and close broker first so
                    // pending asks emit `request.resolved (source: "system")` before
                    // `turn.completed (interrupted)`.
                    active_guard.track_steer(None);
                    session.close_broker();
                    while let Ok(bf) = session.broker_frames.try_recv() {
                        let _ = frames.send(bf);
                    }
                    session.stop().await;
                    active_guard.clear_tracked();
                    return Err("interrupted".to_owned());
                }
                Some(req) = steer_rx.recv() => {
                    tokio::select! {
                        biased;
                        () = stop.wait() => {
                            let _ = req.reply.send(false);
                            active_guard.track_steer(None);
                            session.close_broker();
                            while let Ok(bf) = session.broker_frames.try_recv() {
                                let _ = frames.send(bf);
                            }
                            session.stop().await;
                            active_guard.clear_tracked();
                            return Err("interrupted".to_owned());
                        }
                        res = session.say_with_uuid(&req.prompt, &req.uuid) => {
                            let _ = req.reply.send(res.is_ok());
                        }
                    }
                    continue;
                }
                Some(bf) = session.broker_frames.recv() => {
                    if frames.send(bf).is_err() {
                        break;
                    }
                    continue;
                }
                frame = session.stdout_frames.recv() => frame,
            };
            let Some(mut frame) = frame else {
                break;
            };
            if let CliFrame::Init { session_id, .. } = &frame {
                session.session_id = Some(session_id.clone());
            }
            if matches!(&frame, CliFrame::CompactBoundary { .. }) {
                // Only the system prompt survives compaction, so the next turn re-sends volatile
                // context and compares the roster against what was launched (`server/drivers/claude.ts:1496`).
                session.volatile = None;
                session.roster_now = session.roster_launched.clone();
            }
            if let CliFrame::Result {
                cost,
                usage,
                model_usage,
                ..
            } = &mut frame
            {
                // Site 1: first turn settled (`server/drivers/claude.ts:1403-1406`): pause broker
                // (draining any stray asks while keeping socket for warm reuse) and remove the
                // private system-prompt & mcp/settings temp dirs BEFORE emitting `turn.completed`.
                session.pause_broker();
                while let Ok(bf) = session.broker_frames.try_recv() {
                    let _ = frames.send(bf);
                }
                session.clear_temp_dirs();
                active_guard.clear_tracked();
                *cost =
                    session.turn_cost(&self.data_dir, *cost, model_usage.as_ref(), usage.as_ref());
                self.keep(thread_id, session);
                let _ = frames.send(frame);
                return Ok(());
            }
            if frames.send(frame).is_err() {
                break;
            }
        }
        // Site 3/4: CLI exited mid-turn before answering (`server/drivers/claude.ts:907-910, 1810, 1820`).
        session.close_broker();
        while let Ok(bf) = session.broker_frames.try_recv() {
            let _ = frames.send(bf);
        }
        let error = session.finish_early_exit().await;
        active_guard.clear_tracked();
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::temp::temp_base_for;
    use crate::claude::{ClaudeInstance, PermissionLaunch, Session};
    use serde_json::{Value, json};

    #[tokio::test]
    async fn retire_closes_only_target_idle_session_and_forces_fresh_process_next_turn() {
        let dir = std::env::temp_dir().join(format!("orb-claude-retire-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-claude-cli.ts");
        std::fs::write(
            &script,
            r#"
const readline = require("node:readline");
let n = 0;
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", () => {
  n += 1;
  const id = `tu-${process.pid}-${n}`;
  console.log(JSON.stringify({ type: "system", subtype: "init", session_id: "S-1", model: "claude-sonnet-5" }));
  console.log(JSON.stringify({ type: "assistant", message: { content: [{ type: "tool_use", id, name: "Bash", input: { command: "echo hi" } }] } }));
  console.log(JSON.stringify({ type: "result", is_error: false, stop_reason: "end_turn", total_cost_usd: 0.01 * n }));
});
"#,
        )
        .unwrap();

        let env: HashMap<String, String> = std::env::vars().collect();
        let instance = ClaudeInstance {
            instance_id: "claude".to_owned(),
            cli: script,
            env,
        };
        let pool = SessionPool::new(
            &dir,
            IdlePolicy {
                idle: Duration::from_secs(60),
                most: 4,
            },
        );
        let run_once = |thread_id: &str, session: Session| {
            let pool = Arc::clone(&pool);
            let instance = instance.clone();
            let cwd = dir.join(thread_id);
            let thread_id = thread_id.to_owned();
            async move {
                let (tx, mut rx) = mpsc::unbounded_channel();
                let launch = TurnLaunch {
                    instance,
                    session,
                    model: "claude-sonnet-5".to_owned(),
                    cwd,
                    approval_mode: "full".to_owned(),
                    bot_settings_file: None,
                    hooks: None,
                    permission: None,
                    mcp_http_servers: Vec::new(),
                    prompt: "hi".to_owned(),
                    system_stable: "You are Probe.".to_owned(),
                    system_roster: String::new(),
                    system_volatile: String::new(),
                    mention_turn: false,
                };
                pool.run_turn(&thread_id, launch, tx, Arc::new(StopSignal::default()))
                    .await;
                let mut tool_id = None;
                while let Some(frame) = rx.recv().await {
                    if let CliFrame::Assistant { tools, .. } = frame {
                        tool_id = tools
                            .first()
                            .and_then(|t| t.get("id"))
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                    }
                }
                tool_id.expect("tool id")
            }
        };

        let t1_first = run_once("t-1", Session::New("S-1".to_owned())).await;
        let t2_first = run_once("t-2", Session::New("S-1".to_owned())).await;
        assert_eq!(pool.kept(), 2);

        // Without retire, the next turn on t-1 reuses the same CLI process (`-2`).
        let t1_reused = run_once("t-1", Session::Resume("S-1".to_owned())).await;
        let pid1 = t1_first
            .strip_prefix("tu-")
            .and_then(|s| s.strip_suffix("-1"))
            .expect("t1 pid")
            .to_owned();
        assert_eq!(t1_reused, format!("tu-{pid1}-2"));

        // Retiring t-1 marks only t-1 for next-turn replacement without eagerly closing its
        // paused idle process (matching the original's `sessionCredentials.delete` + lazy `argsKey`
        // replacement); t-2 stays reusable and t-1's next turn closes the old CLI and spawns fresh.
        pool.retire("t-1");
        assert_eq!(pool.kept(), 2);
        let t1_after_retire = run_once("t-1", Session::Resume("S-1".to_owned())).await;
        assert!(t1_after_retire.ends_with("-1"));
        assert_ne!(t1_after_retire, t1_first);
        let pid2 = t2_first
            .strip_prefix("tu-")
            .and_then(|s| s.strip_suffix("-1"))
            .expect("t2 pid")
            .to_owned();
        let t2_reused = run_once("t-2", Session::Resume("S-1".to_owned())).await;
        assert_eq!(t2_reused, format!("tu-{pid2}-2"));

        pool.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn warm_session_delivers_with_roster_note_without_relaunching() {
        let dir = std::env::temp_dir().join(format!("orb-claude-roster-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-claude-cli.ts");
        std::fs::write(
            &script,
            r#"
const readline = require("node:readline");
let n = 0;
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  n += 1;
  const msg = JSON.parse(line);
  const content = String(msg?.message?.content ?? "");
  const id = `tu-${process.pid}-${n}`;
  console.log(JSON.stringify({ type: "system", subtype: "init", session_id: "S-R", model: "claude-sonnet-5" }));
  console.log(JSON.stringify({ type: "assistant", message: { content: [{ type: "text", text: content }, { type: "tool_use", id, name: "Bash", input: { command: "echo hi" } }] } }));
  console.log(JSON.stringify({ type: "result", is_error: false, stop_reason: "end_turn", total_cost_usd: 0.01 * n }));
});
"#,
        )
        .unwrap();

        let env: HashMap<String, String> = std::env::vars().collect();
        let instance = ClaudeInstance {
            instance_id: "claude".to_owned(),
            cli: script,
            env,
        };
        let pool = SessionPool::new(
            &dir,
            IdlePolicy {
                idle: Duration::from_secs(60),
                most: 4,
            },
        );
        let run_turn = |session: Session, prompt: &str, roster: &str| {
            let pool = Arc::clone(&pool);
            let instance = instance.clone();
            let cwd = dir.join("t-r");
            let prompt = prompt.to_owned();
            let roster = roster.to_owned();
            let stable = format!("You are Probe.{roster}\n\nHow you talk");
            async move {
                let (tx, mut rx) = mpsc::unbounded_channel();
                let launch = TurnLaunch {
                    instance,
                    session,
                    model: "claude-sonnet-5".to_owned(),
                    cwd,
                    approval_mode: "full".to_owned(),
                    bot_settings_file: None,
                    hooks: None,
                    permission: None,
                    mcp_http_servers: Vec::new(),
                    prompt,
                    system_stable: stable,
                    system_roster: roster,
                    system_volatile: String::new(),
                    mention_turn: false,
                };
                pool.run_turn("t-r", launch, tx, Arc::new(StopSignal::default()))
                    .await;
                let mut seen_text = String::new();
                let mut tool_id = String::new();
                while let Some(frame) = rx.recv().await {
                    if let CliFrame::Assistant { text, tools, .. } = frame {
                        seen_text = text;
                        tool_id = tools
                            .first()
                            .and_then(|t| t.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                    }
                }
                (tool_id, seen_text)
            }
        };

        let r1 = "\n[TEAM ROSTER]\n- Alpha — Helper [id: a]\n[/TEAM ROSTER]";
        let r2 =
            "\n[TEAM ROSTER]\n- Alpha — Helper [id: a]\n- Beta — Writer [id: b]\n[/TEAM ROSTER]";
        let (id1, text1) = run_turn(Session::New("S-R".to_owned()), "turn 1", r1).await;
        let pid = id1
            .strip_prefix("tu-")
            .and_then(|s| s.strip_suffix("-1"))
            .expect("turn 1 pid")
            .to_owned();
        assert_eq!(text1, "turn 1");

        // Changing roster reuses the exact same CLI process (`-2`) and prepends withRosterNote.
        let (id2, text2) = run_turn(Session::Resume("S-R".to_owned()), "turn 2", r2).await;
        assert_eq!(id2, format!("tu-{pid}-2"));
        assert_eq!(text2, crate::roster::with_roster_note("turn 2", r2, r1));
        assert!(
            text2.starts_with(
                "<system-reminder>\nThe team roster changed since this session started."
            )
        );

        // Next turn with unchanged roster reuses the same process (`-3`) with no duplicate note.
        let (id3, text3) = run_turn(Session::Resume("S-R".to_owned()), "turn 3", r2).await;
        assert_eq!(id3, format!("tu-{pid}-3"));
        assert_eq!(text3, "turn 3");

        pool.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn warm_session_delivers_with_volatile_note_on_first_change_clear_and_mention() {
        let dir =
            std::env::temp_dir().join(format!("orb-claude-volatile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-claude-cli.ts");
        std::fs::write(
            &script,
            r#"
const readline = require("node:readline");
let n = 0;
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  n += 1;
  const msg = JSON.parse(line);
  const content = String(msg?.message?.content ?? "");
  const id = `tu-${process.pid}-${n}`;
  console.log(JSON.stringify({ type: "system", subtype: "init", session_id: "S-V", model: "claude-sonnet-5" }));
  console.log(JSON.stringify({ type: "assistant", message: { content: [{ type: "text", text: content }, { type: "tool_use", id, name: "Bash", input: { command: "echo hi" } }] } }));
  console.log(JSON.stringify({ type: "result", is_error: false, stop_reason: "end_turn", total_cost_usd: 0.01 * n }));
});
"#,
        )
        .unwrap();

        let env: HashMap<String, String> = std::env::vars().collect();
        let instance = ClaudeInstance {
            instance_id: "claude".to_owned(),
            cli: script,
            env,
        };
        let pool = SessionPool::new(
            &dir,
            IdlePolicy {
                idle: Duration::from_secs(60),
                most: 4,
            },
        );
        let run_turn =
            |session: Session, prompt: &str, roster: &str, volatile: &str, mention_turn: bool| {
                let pool = Arc::clone(&pool);
                let instance = instance.clone();
                let cwd = dir.join("t-v");
                let prompt = prompt.to_owned();
                let roster = roster.to_owned();
                let volatile = volatile.to_owned();
                let stable = format!("You are Probe.{roster}\n\nHow you talk");
                async move {
                    let (tx, mut rx) = mpsc::unbounded_channel();
                    let launch = TurnLaunch {
                        instance,
                        session,
                        model: "claude-sonnet-5".to_owned(),
                        cwd,
                        approval_mode: "full".to_owned(),
                        bot_settings_file: None,
                        hooks: None,
                        permission: None,
                        mcp_http_servers: Vec::new(),
                        prompt,
                        system_stable: stable,
                        system_roster: roster,
                        system_volatile: volatile,
                        mention_turn,
                    };
                    pool.run_turn("t-v", launch, tx, Arc::new(StopSignal::default()))
                        .await;
                    let mut seen_text = String::new();
                    let mut tool_id = String::new();
                    while let Some(frame) = rx.recv().await {
                        if let CliFrame::Assistant { text, tools, .. } = frame {
                            seen_text = text;
                            tool_id = tools
                                .first()
                                .and_then(|t| t.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                        }
                    }
                    (tool_id, seen_text)
                }
            };

        let r1 = "\n[TEAM ROSTER]\n- Alpha — Helper [id: a]\n[/TEAM ROSTER]";
        let r2 =
            "\n[TEAM ROSTER]\n- Alpha — Helper [id: a]\n- Beta — Writer [id: b]\n[/TEAM ROSTER]";
        // 1. Fresh launch wraps non-empty volatile with launch=true.
        let (id1, t1) =
            run_turn(Session::New("S-V".to_owned()), "p1", r1, "  vol-1  ", false).await;
        let pid = id1
            .strip_prefix("tu-")
            .and_then(|s| s.strip_suffix("-1"))
            .expect("pid")
            .to_owned();
        assert_eq!(
            t1,
            crate::prompt::with_volatile_note("p1", "  vol-1  ", true)
        );

        // 2. Unchanged volatile & roster sends raw prompt on same PID (`-2`).
        let (id2, t2) = run_turn(
            Session::Resume("S-V".to_owned()),
            "p2",
            r1,
            "  vol-1  ",
            false,
        )
        .await;
        assert_eq!(id2, format!("tu-{pid}-2"));
        assert_eq!(t2, "p2");

        // 3. mention_turn=true forces volatile note even when unchanged (`-3`).
        let (id3, t3) = run_turn(
            Session::Resume("S-V".to_owned()),
            "p3",
            r1,
            "  vol-1  ",
            true,
        )
        .await;
        assert_eq!(id3, format!("tu-{pid}-3"));
        assert_eq!(
            t3,
            crate::prompt::with_volatile_note("p3", "  vol-1  ", false)
        );

        // 4. Both volatile and roster change -> withRosterNote wraps withVolatileNote (`-4`).
        let (id4, t4) = run_turn(Session::Resume("S-V".to_owned()), "p4", r2, "vol-2", false).await;
        assert_eq!(id4, format!("tu-{pid}-4"));
        assert_eq!(
            t4,
            crate::roster::with_roster_note(
                &crate::prompt::with_volatile_note("p4", "vol-2", false),
                r2,
                r1,
            )
        );

        // 5. Cleared volatile sends cleared reminder (`-5`).
        let (id5, t5) = run_turn(Session::Resume("S-V".to_owned()), "p5", r2, "", false).await;
        assert_eq!(id5, format!("tu-{pid}-5"));
        assert_eq!(t5, crate::prompt::with_volatile_note("p5", "", false));
        assert!(t5.contains("have been cleared."));

        pool.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn system_prompt_temp_file_lifecycle_matches_original_four_sites() {
        let dir = std::env::temp_dir().join(format!("orb-claude-life-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-claude-cli.ts");
        std::fs::write(
            &script,
            r#"
const fs = require("node:fs");
const path = require("node:path");
const readline = require("node:readline");
const idx = process.argv.indexOf("--append-system-prompt-file");
const promptFile = idx >= 0 ? process.argv[idx + 1] : "";
let n = 0;
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  n += 1;
  const msg = JSON.parse(line);
  const content = String(msg?.message?.content ?? "");
  const [tag, markerFile, releaseFile] = content.split("|");
  if (markerFile) {
    let dirMode = null, fileMode = null, text = null;
    try { dirMode = (fs.statSync(path.dirname(promptFile)).mode & 0o777).toString(8); } catch {}
    try { fileMode = (fs.statSync(promptFile).mode & 0o777).toString(8); } catch {}
    try { text = fs.readFileSync(promptFile, "utf8"); } catch {}
    fs.writeFileSync(markerFile, JSON.stringify({ file: promptFile, dir: path.dirname(promptFile), dirMode, fileMode, text }));
  }
  if (tag === "CRASH_MID_TURN") {
    console.log(JSON.stringify({ type: "system", subtype: "init", session_id: "S-C", model: "claude-sonnet-5" }));
    process.exit(1);
  }
  const emit = () => {
    const id = `tu-${process.pid}-${n}`;
    console.log(JSON.stringify({ type: "system", subtype: "init", session_id: "S-L", model: "claude-sonnet-5" }));
    console.log(JSON.stringify({ type: "assistant", message: { content: [{ type: "tool_use", id, name: "Bash", input: { command: "echo hi" } }] } }));
    console.log(JSON.stringify({ type: "result", is_error: false, stop_reason: "end_turn", total_cost_usd: 0.01 * n }));
  };
  if (tag === "HOLD_FIRST" && releaseFile) {
    const iv = setInterval(() => {
      if (fs.existsSync(releaseFile)) {
        clearInterval(iv);
        emit();
      }
    }, 15);
    return;
  }
  emit();
});
"#,
        )
        .unwrap();

        let env: HashMap<String, String> = std::env::vars().collect();
        let instance = ClaudeInstance {
            instance_id: "claude".to_owned(),
            cli: script,
            env: env.clone(),
        };
        let pool = SessionPool::new(
            &dir,
            IdlePolicy {
                idle: Duration::from_secs(60),
                most: 4,
            },
        );
        let mk_launch =
            |inst: ClaudeInstance, cwd: PathBuf, session: Session, prompt: String| TurnLaunch {
                instance: inst,
                session,
                model: "claude-sonnet-5".to_owned(),
                cwd,
                approval_mode: "full".to_owned(),
                bot_settings_file: None,
                hooks: None,
                permission: None,
                mcp_http_servers: Vec::new(),
                prompt,
                system_stable: "You are LifeProbe, owner-only prompt.".to_owned(),
                system_roster: String::new(),
                system_volatile: String::new(),
                mention_turn: false,
            };
        let wait_marker = |marker: PathBuf| async move {
            for _ in 0..200 {
                if let Ok(raw) = std::fs::read_to_string(&marker)
                    && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
                {
                    return parsed;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("timed out waiting for marker {}", marker.display());
        };

        // Site 1: visible with 700/600 during Turn 1, removed immediately when Turn 1 settles while staying warm.
        let m1 = dir.join("m1.json");
        let r1 = dir.join("r1.flag");
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let launch1 = mk_launch(
            instance.clone(),
            dir.join("t-settle"),
            Session::New("S-L".to_owned()),
            format!("HOLD_FIRST|{}|{}", m1.display(), r1.display()),
        );
        let pool1 = Arc::clone(&pool);
        let h1 = tokio::spawn(async move {
            pool1
                .run_turn("t-settle", launch1, tx1, Arc::new(StopSignal::default()))
                .await;
        });
        let info1 = wait_marker(m1).await;
        let p_dir1 = PathBuf::from(info1["dir"].as_str().unwrap());
        let p_file1 = PathBuf::from(info1["file"].as_str().unwrap());
        assert_eq!(info1["dirMode"], json!("700"));
        assert_eq!(info1["fileMode"], json!("600"));
        assert_eq!(
            info1["text"],
            json!("You are LifeProbe, owner-only prompt.")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p_dir1).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&p_file1).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::write(&r1, "").unwrap();
        h1.await.unwrap();
        let mut t1_tool = String::new();
        while let Some(frame) = rx1.recv().await {
            if let CliFrame::Assistant { tools, .. } = frame {
                t1_tool = tools[0]["id"].as_str().unwrap().to_owned();
            }
        }
        assert!(
            !p_file1.exists() && !p_dir1.exists(),
            "prompt dir/file must be removed on Turn 1 settle"
        );
        assert_eq!(pool.kept(), 1, "warm CLI must remain kept after Turn 1");

        // Turn 2 reuses the exact same warm CLI process (`-2`) without recreating the deleted prompt file.
        let (tx1b, mut rx1b) = mpsc::unbounded_channel();
        pool.run_turn(
            "t-settle",
            mk_launch(
                instance.clone(),
                dir.join("t-settle"),
                Session::Resume("S-L".to_owned()),
                "PLAIN||".to_owned(),
            ),
            tx1b,
            Arc::new(StopSignal::default()),
        )
        .await;
        let mut t2_tool = String::new();
        while let Some(frame) = rx1b.recv().await {
            if let CliFrame::Assistant { tools, .. } = frame {
                t2_tool = tools[0]["id"].as_str().unwrap().to_owned();
            }
        }
        let pid1 = t1_tool
            .strip_prefix("tu-")
            .and_then(|s| s.strip_suffix("-1"))
            .unwrap();
        assert_eq!(t2_tool, format!("tu-{pid1}-2"));

        // Site 2: spawn/start failure removes both prompt and settings temp dirs.
        let spawn_fail_prefix = format!("orb-test-spawnfail-{}-", uuid::Uuid::new_v4());
        let spawn_fail_settings = format!("orb-test-settingsfail-{}-", uuid::Uuid::new_v4());
        let bad_instance = ClaudeInstance {
            instance_id: "claude".to_owned(),
            cli: dir.join("definitely-missing-binary"),
            env,
        };
        let bad_launch = mk_launch(
            bad_instance,
            dir.join("t-bad"),
            Session::New("S-B".to_owned()),
            "PLAIN||".to_owned(),
        );
        let bad_probe = CliProbe::default();
        let bad_prepared = bad_launch.prepare(&bad_probe, &dir);
        let bad_temp_base = temp_base_for(&bad_prepared.turn_env);
        assert!(
            LiveSession::start_with_prefixes(
                &bad_launch,
                &bad_probe,
                &bad_prepared,
                &dir,
                &spawn_fail_prefix,
                &spawn_fail_settings,
            )
            .await
            .is_err()
        );
        let spawn_leftovers: Vec<_> = std::fs::read_dir(&bad_temp_base)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.starts_with(&spawn_fail_prefix) || name.starts_with(&spawn_fail_settings)
            })
            .collect();
        assert!(
            spawn_leftovers.is_empty(),
            "prompt/settings temp dir leaked on spawn failure"
        );

        // Site 3: mid-turn CLI exit cleans up prompt temp dir immediately.
        let m3 = dir.join("m3.json");
        let (tx3, mut rx3) = mpsc::unbounded_channel();
        pool.run_turn(
            "t-crash",
            mk_launch(
                instance.clone(),
                dir.join("t-crash"),
                Session::New("S-C".to_owned()),
                format!("CRASH_MID_TURN|{}|", m3.display()),
            ),
            tx3,
            Arc::new(StopSignal::default()),
        )
        .await;
        let mut ended_err = None;
        while let Some(frame) = rx3.recv().await {
            if let CliFrame::Ended { error } = frame {
                ended_err = error;
            }
        }
        assert!(ended_err.is_some());
        let info3: Value = serde_json::from_str(&std::fs::read_to_string(&m3).unwrap()).unwrap();
        let p_dir3 = PathBuf::from(info3["dir"].as_str().unwrap());
        assert!(!p_dir3.exists(), "prompt dir must be removed on CLI death");

        // Site 4a: interrupting an in-flight Turn 1 cleans up prompt temp dir.
        let m4a = dir.join("m4a.json");
        let r4a = dir.join("r4a.flag");
        let stop4a = Arc::new(StopSignal::default());
        let (tx4a, mut rx4a) = mpsc::unbounded_channel();
        let pool4a = Arc::clone(&pool);
        let stop4a_c = Arc::clone(&stop4a);
        let launch4a = mk_launch(
            instance.clone(),
            dir.join("t-stop"),
            Session::New("S-4A".to_owned()),
            format!("HOLD_FIRST|{}|{}", m4a.display(), r4a.display()),
        );
        let h4a = tokio::spawn(async move {
            pool4a.run_turn("t-stop", launch4a, tx4a, stop4a_c).await;
        });
        let info4a = wait_marker(m4a).await;
        let p_dir4a = PathBuf::from(info4a["dir"].as_str().unwrap());
        assert!(p_dir4a.exists());
        stop4a.request();
        h4a.await.unwrap();
        let mut err4a = None;
        while let Some(frame) = rx4a.recv().await {
            if let CliFrame::Ended { error } = frame {
                err4a = error;
            }
        }
        assert_eq!(err4a.as_deref(), Some("interrupted"));
        assert!(!p_dir4a.exists(), "prompt dir must be removed on interrupt");

        // Site 4b: server shutdown (`SessionPool::close_all`) immediately removes in-flight prompt temp dir.
        let m4b = dir.join("m4b.json");
        let r4b = dir.join("r4b.flag");
        let (tx4b, _rx4b) = mpsc::unbounded_channel();
        let pool4b = Arc::clone(&pool);
        let launch4b = mk_launch(
            instance,
            dir.join("t-shut"),
            Session::New("S-4B".to_owned()),
            format!("HOLD_FIRST|{}|{}", m4b.display(), r4b.display()),
        );
        let h4b = tokio::spawn(async move {
            pool4b
                .run_turn("t-shut", launch4b, tx4b, Arc::new(StopSignal::default()))
                .await;
        });
        let info4b = wait_marker(m4b).await;
        let p_dir4b = PathBuf::from(info4b["dir"].as_str().unwrap());
        assert!(p_dir4b.exists());
        pool.close_all();
        assert!(
            !p_dir4b.exists(),
            "prompt dir must be removed immediately on close_all()"
        );
        h4b.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn b2_launch_emits_autocompact_non_hook_settings_and_hardened_env() {
        let dir = std::env::temp_dir().join(format!("orb-claude-b2-{}", uuid::Uuid::new_v4()));
        let home_dir = dir.join("place-home");
        let tmp_dir = dir.join("place-tmp");
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let script = dir.join("fake-claude-cli.ts");
        std::fs::write(
            &script,
            r#"
const fs = require("node:fs");
const path = require("node:path");
const readline = require("node:readline");
const argv = process.argv.slice(2);
if (argv[0] === "--version") {
  process.stdout.write("2.1.232 (Claude Code)\n");
  process.exit(0);
}
if (argv[0] === "--help") {
  process.stdout.write("Options:\n  --model <model>\n  --autocompact <tokens>\n");
  process.exit(0);
}
const argAfter = (flag) => {
  const i = argv.indexOf(flag);
  return i >= 0 ? argv[i + 1] : null;
};
const settingsFile = argAfter("--settings");
const mcpFile = argAfter("--mcp-config");
const promptFile = argAfter("--append-system-prompt-file");
let n = 0;
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  n += 1;
  const msg = JSON.parse(line);
  const [markerFile, releaseFile] = String(msg?.message?.content ?? "").split("|");
  if (markerFile && n === 1) {
    const statMode = (p) => { try { return (fs.statSync(p).mode & 0o777).toString(8); } catch { return null; } };
    fs.writeFileSync(markerFile, JSON.stringify({
      argv,
      env: {
        BASH_MAX_TIMEOUT_MS: process.env.BASH_MAX_TIMEOUT_MS ?? null,
        NPM_CONFIG_LOGLEVEL: process.env.NPM_CONFIG_LOGLEVEL ?? null,
        CLAUDE_CODE_DISABLE_BACKGROUND_TASKS: process.env.CLAUDE_CODE_DISABLE_BACKGROUND_TASKS ?? null,
        CLAUDE_CODE_DISABLE_CRON: process.env.CLAUDE_CODE_DISABLE_CRON ?? null,
        CLAUDECODE: process.env.CLAUDECODE ?? null,
        CLAUDE_CODE_ENTRYPOINT: process.env.CLAUDE_CODE_ENTRYPOINT ?? null,
        XAI_API_KEY: process.env.XAI_API_KEY ?? null,
        OMB_CLOUD_TEST: process.env.OMB_CLOUD_TEST ?? null,
        OMB_LICENSE_KEY: process.env.OMB_LICENSE_KEY ?? null,
        ANTHROPIC_API_KEY: process.env.ANTHROPIC_API_KEY ?? null,
      },
      settingsFile,
      settingsDir: settingsFile ? path.dirname(settingsFile) : null,
      settingsDirMode: settingsFile ? statMode(path.dirname(settingsFile)) : null,
      settingsFileMode: settingsFile ? statMode(settingsFile) : null,
      settingsJson: settingsFile ? JSON.parse(fs.readFileSync(settingsFile, "utf8")) : null,
      mcpFile,
      mcpDir: mcpFile ? path.dirname(mcpFile) : null,
      mcpFileMode: mcpFile ? statMode(mcpFile) : null,
      mcpJson: mcpFile ? JSON.parse(fs.readFileSync(mcpFile, "utf8")) : null,
      promptDir: promptFile ? path.dirname(promptFile) : null,
    }));
  }
  const emit = () => {
    const id = `tu-${process.pid}-${n}`;
    console.log(JSON.stringify({ type: "system", subtype: "init", session_id: "S-B2", model: "claude-sonnet-5" }));
    console.log(JSON.stringify({ type: "assistant", message: { content: [{ type: "tool_use", id, name: "Bash", input: { command: "echo ok" } }] } }));
    console.log(JSON.stringify({ type: "result", is_error: false, stop_reason: "end_turn", total_cost_usd: 0.01 * n }));
  };
  if (releaseFile && n === 1) {
    const iv = setInterval(() => {
      if (fs.existsSync(releaseFile)) {
        clearInterval(iv);
        emit();
      }
    }, 15);
    return;
  }
  emit();
});
"#,
        )
        .unwrap();

        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.insert("HOME".to_owned(), home_dir.to_string_lossy().into_owned());
        env.insert("TMPDIR".to_owned(), tmp_dir.to_string_lossy().into_owned());
        env.insert("CLAUDECODE".to_owned(), "1".to_owned());
        env.insert("CLAUDE_CODE_ENTRYPOINT".to_owned(), "cli".to_owned());
        env.insert("XAI_API_KEY".to_owned(), "secret-xai".to_owned());
        env.insert("OMB_CLOUD_TEST".to_owned(), "secret-cloud".to_owned());
        env.insert("OMB_LICENSE_KEY".to_owned(), "secret-lic".to_owned());
        env.insert("ANTHROPIC_API_KEY".to_owned(), "secret-anth".to_owned());

        let instance = ClaudeInstance {
            instance_id: "claude".to_owned(),
            cli: script,
            env,
        };
        let pool = SessionPool::new(
            &dir,
            IdlePolicy {
                idle: Duration::from_secs(60),
                most: 4,
            },
        );
        let marker = dir.join("b2-marker.json");
        let release = dir.join("b2-release.flag");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let perm = PermissionLaunch {
            bot_id: "bot-b2".to_owned(),
            thread_id: "t-b2".to_owned(),
            proxy_exe: PathBuf::from("/fake/launch-isolated-server"),
            proxy_subcommand: "omb-permission-proxy".to_owned(),
        };
        let launch = TurnLaunch {
            instance: instance.clone(),
            session: Session::New("S-B2".to_owned()),
            model: "claude-sonnet-5".to_owned(),
            cwd: dir.join("t-b2"),
            approval_mode: "full".to_owned(),
            bot_settings_file: None,
            hooks: None,
            permission: Some(perm.clone()),
            mcp_http_servers: Vec::new(),
            prompt: format!("{}|{}", marker.display(), release.display()),
            system_stable: "You are B2Probe.".to_owned(),
            system_roster: String::new(),
            system_volatile: String::new(),
            mention_turn: false,
        };
        let pool1 = Arc::clone(&pool);
        let h1 = tokio::spawn(async move {
            pool1
                .run_turn("t-b2", launch, tx, Arc::new(StopSignal::default()))
                .await;
        });

        let info: Value = {
            let mut found = None;
            for _ in 0..200 {
                if let Ok(raw) = std::fs::read_to_string(&marker)
                    && let Ok(v) = serde_json::from_str::<Value>(&raw)
                {
                    found = Some(v);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            found.expect("b2 marker")
        };

        let argv: Vec<&str> = info["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let ac_idx = argv
            .iter()
            .position(|a| *a == "--autocompact")
            .expect("--autocompact present");
        assert_eq!(argv[ac_idx + 1], "200000");
        assert!(!argv.contains(&"--replay-user-messages"));
        assert!(!argv.contains(&"--system-prompt-snapshot"));
        let mcp_idx = argv
            .iter()
            .position(|a| *a == "--mcp-config")
            .expect("--mcp-config present");
        let allow_idx = argv
            .iter()
            .position(|a| *a == "--allowedTools")
            .expect("--allowedTools present");
        let set_idx = argv
            .iter()
            .position(|a| *a == "--settings")
            .expect("--settings present");
        assert!(mcp_idx < allow_idx && allow_idx < set_idx);
        assert_eq!(argv[allow_idx + 1], "mcp__ogb");

        // Shared private `omb-mcp-*` temp dir holds both `mcp.json` and `auth-settings.json` (700/600).
        assert_eq!(info["settingsDir"], info["mcpDir"]);
        assert_eq!(info["settingsDirMode"], json!("700"));
        assert_eq!(info["settingsFileMode"], json!("600"));
        assert_eq!(info["mcpFileMode"], json!("600"));
        let ogb = &info["mcpJson"]["mcpServers"]["ogb"];
        assert_eq!(ogb["command"], json!("/fake/launch-isolated-server"));
        assert_eq!(ogb["args"][0], json!("omb-permission-proxy"));
        assert_eq!(ogb["env"], json!({}));
        assert_eq!(ogb["alwaysLoad"], json!(true));
        let bound_sock = PathBuf::from(ogb["args"][1].as_str().unwrap());
        assert!(
            bound_sock.exists(),
            "permission broker socket must exist while live"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&bound_sock).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            info["settingsJson"],
            json!({
                "env": {
                    "ENABLE_TOOL_SEARCH": "true",
                    "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1"
                },
                "claudeMdExcludes": [
                    home_dir.join(".claude").join("CLAUDE.md").to_string_lossy().into_owned(),
                    home_dir.join(".claude").join("rules").join("**").to_string_lossy().into_owned(),
                ]
            })
        );
        assert!(info["settingsJson"].get("hooks").is_none());

        // Environment shaping & credential stripping
        assert_eq!(info["env"]["BASH_MAX_TIMEOUT_MS"], json!("86400000"));
        assert_eq!(info["env"]["NPM_CONFIG_LOGLEVEL"], json!("error"));
        assert_eq!(
            info["env"]["CLAUDE_CODE_DISABLE_BACKGROUND_TASKS"],
            json!("1")
        );
        assert_eq!(info["env"]["CLAUDE_CODE_DISABLE_CRON"], json!("1"));
        for stripped in [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "XAI_API_KEY",
            "OMB_CLOUD_TEST",
            "OMB_LICENSE_KEY",
            "ANTHROPIC_API_KEY",
        ] {
            assert!(
                info["env"][stripped].is_null(),
                "{stripped} should be stripped"
            );
        }

        let settings_dir = PathBuf::from(info["settingsDir"].as_str().unwrap());
        let prompt_dir = PathBuf::from(info["promptDir"].as_str().unwrap());
        assert!(settings_dir.starts_with(&tmp_dir));
        assert!(prompt_dir.starts_with(&tmp_dir));
        assert!(settings_dir.exists());
        assert!(prompt_dir.exists());

        // Release Turn 1 -> both temp dirs gone immediately, warm session kept for Turn 2
        std::fs::write(&release, "").unwrap();
        h1.await.unwrap();
        let mut t1_tool = String::new();
        while let Some(frame) = rx.recv().await {
            if let CliFrame::Assistant { tools, .. } = frame {
                t1_tool = tools[0]["id"].as_str().unwrap().to_owned();
            }
        }
        assert!(
            !settings_dir.exists(),
            "settings temp dir must be removed on Turn 1 settle"
        );
        assert!(
            !prompt_dir.exists(),
            "prompt temp dir must be removed on Turn 1 settle"
        );
        assert_eq!(pool.kept(), 1);

        // Turn 2 reuses the exact same CLI process (`-2`) and keeps the broker socket alive.
        assert!(
            bound_sock.exists(),
            "warm session keeps broker socket between turns"
        );
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        pool.run_turn(
            "t-b2",
            TurnLaunch {
                instance,
                session: Session::Resume("S-B2".to_owned()),
                model: "claude-sonnet-5".to_owned(),
                cwd: dir.join("t-b2"),
                approval_mode: "full".to_owned(),
                bot_settings_file: None,
                hooks: None,
                permission: Some(perm),
                mcp_http_servers: Vec::new(),
                prompt: "turn 2|".to_owned(),
                system_stable: "You are B2Probe.".to_owned(),
                system_roster: String::new(),
                system_volatile: String::new(),
                mention_turn: false,
            },
            tx2,
            Arc::new(StopSignal::default()),
        )
        .await;
        let mut t2_tool = String::new();
        while let Some(frame) = rx2.recv().await {
            if let CliFrame::Assistant { tools, .. } = frame {
                t2_tool = tools[0]["id"].as_str().unwrap().to_owned();
            }
        }
        let pid = t1_tool
            .strip_prefix("tu-")
            .and_then(|s| s.strip_suffix("-1"))
            .unwrap();
        assert_eq!(t2_tool, format!("tu-{pid}-2"));

        pool.close_all();
        assert!(!bound_sock.exists(), "close_all must unlink broker socket");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn pid_is_gone(raw: u32) -> bool {
        use rustix::io::Errno;
        use rustix::process::{Pid, test_kill_process};
        let Some(pid) = i32::try_from(raw).ok().and_then(Pid::from_raw) else {
            return true;
        };
        matches!(test_kill_process(pid), Err(Errno::SRCH))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_and_close_all_kill_child_and_background_grandchild_processes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("orb-pool-tree-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1) Active turn interrupted via `StopSignal` -> `LiveSession::stop` kills both child and
        //    its background grandchild (`sleep 30 &`).
        let pids_stop = dir.join("stop-pids.txt");
        let tmp_stop = dir.join("stop-pids.tmp");
        let stop_cli = dir.join("hang-with-grandchild.sh");
        std::fs::write(
            &stop_cli,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '2.1.300'; exit 0; fi\nif [ \"$1\" = \"--help\" ]; then echo '--autocompact'; exit 0; fi\nread _line\nsleep 30 &\ngc=$!\nprintf '%s %s\\n' \"$$\" \"$gc\" > '{}'\nmv '{}' '{}'\nprintf '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"S-STOP\",\"model\":\"claude-sonnet-5\"}}\\n'\nwait\n",
                tmp_stop.display(),
                tmp_stop.display(),
                pids_stop.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stop_cli, std::fs::Permissions::from_mode(0o755)).unwrap();

        let env: HashMap<String, String> = std::env::vars().collect();
        let pool = SessionPool::new(
            &dir,
            IdlePolicy {
                idle: Duration::from_secs(60),
                most: 4,
            },
        );
        let stop = Arc::new(StopSignal::default());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let pool_c = Arc::clone(&pool);
        let stop_c = Arc::clone(&stop);
        let launch = TurnLaunch {
            instance: ClaudeInstance {
                instance_id: "claude".to_owned(),
                cli: stop_cli,
                env: env.clone(),
            },
            session: Session::New("S-STOP".to_owned()),
            model: "claude-sonnet-5".to_owned(),
            cwd: dir.join("t-stop-tree"),
            approval_mode: "full".to_owned(),
            bot_settings_file: None,
            hooks: None,
            permission: None,
            mcp_http_servers: Vec::new(),
            prompt: "hold".to_owned(),
            system_stable: "You are TreeProbe.".to_owned(),
            system_roster: String::new(),
            system_volatile: String::new(),
            mention_turn: false,
        };
        let handle = tokio::spawn(async move {
            pool_c.run_turn("t-stop-tree", launch, tx, stop_c).await;
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !pids_stop.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "CLI did not record grandchild PID"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let raw = std::fs::read_to_string(&pids_stop).unwrap();
        let mut parts = raw.split_whitespace();
        let child_pid: u32 = parts.next().unwrap().parse().unwrap();
        let gc_pid: u32 = parts.next().unwrap().parse().unwrap();
        assert!(!pid_is_gone(child_pid));
        assert!(!pid_is_gone(gc_pid));

        stop.request();
        handle.await.unwrap();
        let mut ended_err = None;
        while let Some(frame) = rx.recv().await {
            if let CliFrame::Ended { error } = frame {
                ended_err = error;
            }
        }
        assert_eq!(ended_err.as_deref(), Some("interrupted"));
        assert!(pid_is_gone(child_pid), "CLI child PID must be dead on stop");
        assert!(
            pid_is_gone(gc_pid),
            "background grandchild PID must be dead on stop"
        );

        // 2) Kept idle session that spawned a lingering grandchild -> `SessionPool::close_all`
        //    reaps both the kept child and its background grandchild.
        let pids_idle = dir.join("idle-pids.txt");
        let tmp_idle = dir.join("idle-pids.tmp");
        let idle_cli = dir.join("idle-with-grandchild.sh");
        std::fs::write(
            &idle_cli,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '2.1.300'; exit 0; fi\nif [ \"$1\" = \"--help\" ]; then echo '--autocompact'; exit 0; fi\nread _line\nsleep 30 >/dev/null 2>&1 &\ngc=$!\nprintf '%s %s\\n' \"$$\" \"$gc\" > '{}'\nmv '{}' '{}'\nprintf '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"S-IDLE\",\"model\":\"claude-sonnet-5\"}}\\n'\nprintf '{{\"type\":\"result\",\"is_error\":false,\"stop_reason\":\"end_turn\",\"total_cost_usd\":0.01}}\\n'\nread _eof\n",
                tmp_idle.display(),
                tmp_idle.display(),
                pids_idle.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&idle_cli, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx2, _rx2) = mpsc::unbounded_channel();
        pool.run_turn(
            "t-idle-tree",
            TurnLaunch {
                instance: ClaudeInstance {
                    instance_id: "claude".to_owned(),
                    cli: idle_cli,
                    env,
                },
                session: Session::New("S-IDLE".to_owned()),
                model: "claude-sonnet-5".to_owned(),
                cwd: dir.join("t-idle-tree"),
                approval_mode: "full".to_owned(),
                bot_settings_file: None,
                hooks: None,
                permission: None,
                mcp_http_servers: Vec::new(),
                prompt: "go".to_owned(),
                system_stable: "You are IdleTreeProbe.".to_owned(),
                system_roster: String::new(),
                system_volatile: String::new(),
                mention_turn: false,
            },
            tx2,
            Arc::new(StopSignal::default()),
        )
        .await;
        assert_eq!(pool.kept(), 1);
        let raw2 = std::fs::read_to_string(&pids_idle).unwrap();
        let mut parts2 = raw2.split_whitespace();
        let idle_child_pid: u32 = parts2.next().unwrap().parse().unwrap();
        let idle_gc_pid: u32 = parts2.next().unwrap().parse().unwrap();
        assert!(!pid_is_gone(idle_gc_pid));

        pool.close_all();
        assert!(pid_is_gone(idle_child_pid), "idle child must be dead");
        assert!(
            pid_is_gone(idle_gc_pid),
            "idle grandchild must be dead after close_all"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn early_exit_propagates_exit_code_and_bounded_stderr_tail() {
        let dir = std::env::temp_dir().join(format!("orb-pool-stderr-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("crash-with-stderr.ts");
        std::fs::write(
            &script,
            r#"
const readline = require("node:readline");
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", () => {
  console.log(JSON.stringify({ type: "system", subtype: "init", session_id: "S-ERR", model: "claude-sonnet-5" }));
  process.stderr.write("PREFIX_SHOULD_BE_DROPPED " + "x".repeat(6000) + " FATAL_TAIL: no space left on device\n");
  process.exit(7);
});
"#,
        )
        .unwrap();

        let env: HashMap<String, String> = std::env::vars().collect();
        let pool = SessionPool::new(
            &dir,
            IdlePolicy {
                idle: Duration::from_secs(60),
                most: 4,
            },
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        pool.run_turn(
            "t-stderr",
            TurnLaunch {
                instance: ClaudeInstance {
                    instance_id: "claude".to_owned(),
                    cli: script,
                    env,
                },
                session: Session::New("S-ERR".to_owned()),
                model: "claude-sonnet-5".to_owned(),
                cwd: dir.join("t-stderr"),
                approval_mode: "full".to_owned(),
                bot_settings_file: None,
                hooks: None,
                permission: None,
                mcp_http_servers: Vec::new(),
                prompt: "boom".to_owned(),
                system_stable: "You are StderrProbe.".to_owned(),
                system_roster: String::new(),
                system_volatile: String::new(),
                mention_turn: false,
            },
            tx,
            Arc::new(StopSignal::default()),
        )
        .await;

        let mut ended_err = None;
        while let Some(frame) = rx.recv().await {
            if let CliFrame::Ended { error } = frame {
                ended_err = error;
            }
        }
        let msg = ended_err.expect("early exit must report an error");
        assert!(
            msg.starts_with("claude exited 7 before result: "),
            "unexpected exit error: {msg}"
        );
        assert!(msg.contains("FATAL_TAIL: no space left on device"));
        assert!(!msg.contains("PREFIX_SHOULD_BE_DROPPED"));
        let tail = msg.strip_prefix("claude exited 7 before result: ").unwrap();
        assert!(crate::js::utf16_len(tail) <= 300);
        assert_eq!(
            crate::host_fault::host_fault_of(&msg, Some("exit_before_result")),
            Some(crate::host_fault::HostFault::DiskFull)
        );

        pool.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_steer_writes_uuid_user_frame_to_active_cli_stdin() {
        let dir = std::env::temp_dir().join(format!("orb-claude-steer-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let gate = dir.join("release.gate");
        let ready = dir.join("ready.flag");
        let script = dir.join("fake-claude-cli.ts");
        std::fs::write(
            &script,
            r#"
const fs = require("node:fs");
const readline = require("node:readline");
const gate = process.env.TEST_GATE;
const ready = process.env.TEST_READY;
let running = false;
let steered = [];
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  const msg = JSON.parse(line);
  if (running) {
    steered.push({ text: String(msg?.message?.content ?? ""), uuid: String(msg?.uuid ?? "") });
    return;
  }
  running = true;
  console.log(JSON.stringify({ type: "system", subtype: "init", session_id: "S-STEER", model: "claude-sonnet-5" }));
  fs.writeFileSync(ready, "1");
  const poll = setInterval(() => {
    if (!fs.existsSync(gate)) return;
    clearInterval(poll);
    const summary = steered.map((s) => `${s.text}@${s.uuid.length > 0}`).join("|");
    console.log(JSON.stringify({ type: "assistant", message: { content: [{ type: "text", text: `done:${summary}` }] } }));
    console.log(JSON.stringify({ type: "result", is_error: false, stop_reason: "end_turn", total_cost_usd: 0.01 }));
    running = false;
    steered = [];
  }, 15);
});
"#,
        )
        .unwrap();

        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.insert("TEST_GATE".to_owned(), gate.to_string_lossy().into_owned());
        env.insert(
            "TEST_READY".to_owned(),
            ready.to_string_lossy().into_owned(),
        );
        let pool = SessionPool::new(
            &dir,
            IdlePolicy {
                idle: Duration::from_secs(60),
                most: 4,
            },
        );
        // Steering an idle/missing thread returns false.
        assert!(!pool.steer("t-steer", "too early").await);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let launch = TurnLaunch {
            instance: ClaudeInstance {
                instance_id: "claude".to_owned(),
                cli: script,
                env,
            },
            session: Session::New("S-STEER".to_owned()),
            model: "claude-sonnet-5".to_owned(),
            cwd: dir.join("t-steer"),
            approval_mode: "full".to_owned(),
            bot_settings_file: None,
            hooks: None,
            permission: None,
            mcp_http_servers: Vec::new(),
            prompt: "first".to_owned(),
            system_stable: "You are Steer.".to_owned(),
            system_roster: String::new(),
            system_volatile: String::new(),
            mention_turn: false,
        };
        let pool_bg = Arc::clone(&pool);
        let turn_task = tokio::spawn(async move {
            pool_bg
                .run_turn("t-steer", launch, tx, Arc::new(StopSignal::default()))
                .await;
        });

        for _ in 0..200 {
            if ready.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(ready.exists(), "turn never became active");

        assert!(pool.steer("t-steer", "live follow-up").await);
        // Small pause so the child reads stdin before the gate opens.
        tokio::time::sleep(Duration::from_millis(40)).await;
        std::fs::write(&gate, "go").unwrap();

        let mut reply = String::new();
        while let Some(frame) = rx.recv().await {
            if let CliFrame::Assistant { text, .. } = frame {
                reply = text;
            }
        }
        turn_task.await.unwrap();
        assert_eq!(reply, "done:live follow-up@true");
        // After settlement, steering returns false again.
        assert!(!pool.steer("t-steer", "too late").await);

        pool.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
