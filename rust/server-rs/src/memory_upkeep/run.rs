//! The steps of `createMemoryUpkeep` (`server/memory-upkeep.ts:274-959`) as plain functions: each
//! does what the original does between two awaits, and asks its host for the one thing it cannot
//! do itself, the model call ([`UpkeepHost::ask`]). See the module's header for what runs when.

use std::collections::HashSet;
use std::path::Path;

use super::capture::{
    Candidate, CandidateKind, CaptureBatch, CapturePromptInput, CaptureTurn, capture_item_limit,
    capture_prompt, capture_size, new_candidates, parse_candidates, stated_in_conversation,
};
use super::dream::{
    DREAM_FIRST_LOOKBACK_MS, DREAM_MIN_CONVERSATIONS, DreamConversation, check_dream_facts,
    dream_prompt, parse_dream,
};
use super::entries::{
    fact_identity, is_expired, line_fact_identity, notebook_identities, parse_memory_entries,
};
use super::files::{ARCHIVE_TOPIC, MemoryFiles, MemoryUpdate, is_forgotten};
use super::json::Js;
use super::organize::{MAX_MOVES, apply_moves, organize_candidates, organize_prompt, parse_moves};
use super::state::{MAX_CORE, UpkeepState, drop_pending, save_pending};
use super::text::locale_compare;
use super::tidy::{
    Contradiction, apply_tidy, contradiction_candidates, contradiction_prompt,
    parse_contradictions, plan_changes, plan_tidy,
};
use super::topics::merge_topic_text;
use crate::memory_journal::MemoryJournal;
use crate::store::Res;
use crate::workspace::{ensure_workspace, list_memory_topics, memory_topic_index};

/// One capture call reads at most this much of one bot's waiting chats; the rest wait.
pub const CAPTURE_CALL_MAX_TURNS: usize = 12;
pub const CAPTURE_CALL_MAX_BYTES: usize = 24_000;
/// A chat that goes quiet takes along its bot's other chats that would go quiet within this long.
pub const CAPTURE_GATHER_MS: i64 = 15_000;
pub const MODEL_TIMEOUT_MS: i64 = 60_000;
/// A dream reads up to twenty chats at once, so it gets longer than a capture call.
pub const DREAM_TIMEOUT_MS: i64 = 180_000;
pub const MAX_TOPIC_CHECKS: usize = 4;
/// How often the timer looks for a tidy or a dream that is due; the first look is a minute after
/// start.
pub const TIDY_CHECK_MS: i64 = 10 * 60_000;
pub const FIRST_TICK_MS: i64 = 60_000;
pub const MIN_ENTRIES_FOR_CONTRADICTIONS: usize = 5;
pub const TOPIC_MAX_BYTES: usize = 64 * 1024;
/// A dream's ideas are offered until the next day's dream; older ones are dropped.
pub const IDEAS_FOR_MS: f64 = 24.0 * 60.0 * 60_000.0;
pub const NO_DREAM_ENGINE: &str =
    "This bot's engine cannot make the background model call a dream uses.";
pub const NO_TEXT_ENGINE: &str = "This bot's engine cannot make the quick background model call upkeep uses, so only expired notes and exact duplicates are tidied.";
const ARCHIVE_PATH: &str = "memory/archive.md";

/// `UpkeepBot` (`server/memory-upkeep.ts:39-44`). A flag the bot's record does not hold is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpkeepBot {
    pub id: String,
    pub name: String,
    pub memory_upkeep: Option<bool>,
    pub memory_enabled: Option<bool>,
}

/// `upkeepEnabled` (`server/memory-upkeep.ts:46-48`): on unless either switch is `false`.
pub fn upkeep_enabled(bot: Option<&UpkeepBot>) -> bool {
    bot.is_some_and(|bot| bot.memory_upkeep != Some(false) && bot.memory_enabled != Some(false))
}

/// `UpkeepDeps` (`server/memory-upkeep.ts:50-69`), with the model call and the two things the
/// original keeps in closures (`generation`, `paused`) so a step can tell it was overtaken.
pub trait UpkeepHost {
    fn bots(&self) -> Vec<UpkeepBot>;
    fn bot(&self, id: &str) -> Option<UpkeepBot>;
    /// `Boolean(deps.engine(botId)?.generateText)`.
    fn has_text_engine(&self, bot_id: &str) -> bool;
    /// `askModel`: one model call with no tools; `None` when it fails or does not answer in
    /// `timeout_ms`. NOT ported: the call itself and its timeout.
    fn ask(&mut self, bot_id: &str, prompt: &str, timeout_ms: i64) -> Option<String>;
    fn busy(&self, bot_id: &str) -> bool;
    /// How many of `texts` went into the person's About me.
    fn add_to_about_me(&mut self, bot_id: &str, bot_name: &str, texts: &[String]) -> usize;
    fn source_label(&self, bot_id: &str, thread_id: &str) -> String;
    /// Asked again at capture, so a turn queued before a visibility change is dropped.
    fn may_capture(&self, bot_id: &str, thread_id: &str) -> bool;
    /// Whether `deps.conversations` exists: without it a bot cannot dream.
    fn can_dream(&self) -> bool;
    /// The person's chats with a bot since a time (`NaN` when the saved time is not a number).
    fn conversations(&mut self, bot_id: &str, since: f64) -> Vec<DreamConversation>;
    /// The one bot that dreams tonight, if any.
    fn dreamer(&self) -> Option<String>;
    /// Local hour (0-23) after which the nightly tidy-up runs.
    fn tidy_hour(&self) -> i64;
    /// `deps.now()`, in milliseconds.
    fn now_ms(&self) -> i64;
    /// `Date.now()`: the budget of a tidy's topic checks runs on the real clock.
    fn wall_ms(&self) -> i64;
    /// Raised by `stop`: a step that began under an older generation writes nothing more.
    fn generation(&self) -> u64;
    /// Set between `pause` and `resume` (a backup is being made).
    fn paused(&self) -> bool;
    fn log(&mut self, line: &str);
}

/// What a step works with: the memory files, the journal of their changes, and the host.
pub struct Ctx<'a> {
    pub files: MemoryFiles<'a>,
    pub journal: &'a mut MemoryJournal,
    pub host: &'a mut dyn UpkeepHost,
}

impl Ctx<'_> {
    fn data_dir(&self) -> &Path {
        self.files.data_dir
    }

    fn cancelled(&self, started: u64) -> bool {
        started != self.host.generation() || self.host.paused()
    }

    fn enabled(&self, bot_id: &str) -> bool {
        upkeep_enabled(self.host.bot(bot_id).as_ref())
    }

    /// `recordMemoryChange` with the actor `upkeep`.
    fn journal(
        &mut self,
        bot_id: &str,
        path: &str,
        via: &str,
        thread_id: Option<&str>,
        before: Option<&str>,
        after: Option<&str>,
    ) {
        self.journal.record_change(
            self.files.data_dir,
            bot_id,
            path,
            "upkeep",
            via,
            thread_id,
            before,
            after,
        );
    }
}

/// `TidyReport` (`server/memory-upkeep.ts:71-82`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TidyReport {
    pub at: i64,
    pub expired: usize,
    pub duplicates: usize,
    pub superseded: usize,
    pub deferred: usize,
    pub organized: Option<usize>,
    pub contradictions_checked: bool,
    pub topic_checks: Option<usize>,
    pub topics_deferred: Option<usize>,
    pub note: Option<String>,
}

/// `CaptureReport` (`server/memory-upkeep.ts:84-91`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureReport {
    pub at: i64,
    pub added: usize,
    pub topics: usize,
    pub about_me: usize,
    pub organized: Option<usize>,
    pub note: Option<String>,
}

/// `DreamReport` (`server/memory-upkeep.ts:93-101`). `learned` pairs a fact with the file it went
/// to, `outdated` an old note with what replaced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DreamReport {
    pub at: i64,
    pub conversations: usize,
    pub learned: Vec<(String, String)>,
    pub outdated: Vec<(String, String)>,
    pub ideas: Vec<String>,
    pub about_me: usize,
    pub note: Option<String>,
}

fn with_optional(
    mut entries: Vec<(String, Js)>,
    key: &str,
    value: Option<Js>,
) -> Vec<(String, Js)> {
    if let Some(value) = value {
        entries.push((key.to_owned(), value));
    }
    entries
}

pub(crate) fn tidy_stopped_report(at: i64) -> TidyReport {
    TidyReport {
        at,
        expired: 0,
        duplicates: 0,
        superseded: 0,
        deferred: 0,
        organized: None,
        contradictions_checked: false,
        topic_checks: None,
        topics_deferred: None,
        note: Some("Memory upkeep is off or paused; no further changes were made.".to_owned()),
    }
}

impl TidyReport {
    /// The report as the state file and the routes hold it, keys in the original's order.
    pub fn to_js(&self) -> Js {
        let mut entries = vec![
            ("at".to_owned(), Js::Num(self.at as f64)),
            ("expired".to_owned(), Js::number(self.expired)),
            ("duplicates".to_owned(), Js::number(self.duplicates)),
            ("superseded".to_owned(), Js::number(self.superseded)),
            ("deferred".to_owned(), Js::number(self.deferred)),
        ];
        entries = with_optional(entries, "organized", self.organized.map(Js::number));
        entries.push((
            "contradictionsChecked".to_owned(),
            Js::Bool(self.contradictions_checked),
        ));
        entries = with_optional(entries, "topicChecks", self.topic_checks.map(Js::number));
        entries = with_optional(
            entries,
            "topicsDeferred",
            self.topics_deferred.map(Js::number),
        );
        Js::Obj(with_optional(
            entries,
            "note",
            self.note.as_deref().map(Js::string),
        ))
    }
}

impl CaptureReport {
    pub(crate) fn empty(at: i64, note: &str) -> Self {
        Self {
            at,
            added: 0,
            topics: 0,
            about_me: 0,
            organized: None,
            note: Some(note.to_owned()),
        }
    }

    pub fn to_js(&self) -> Js {
        let mut entries = vec![
            ("at".to_owned(), Js::Num(self.at as f64)),
            ("added".to_owned(), Js::number(self.added)),
            ("topics".to_owned(), Js::number(self.topics)),
            ("aboutMe".to_owned(), Js::number(self.about_me)),
        ];
        entries = with_optional(entries, "organized", self.organized.map(Js::number));
        Js::Obj(with_optional(
            entries,
            "note",
            self.note.as_deref().map(Js::string),
        ))
    }
}

impl DreamReport {
    fn empty(at: i64, note: &str, conversations: usize) -> Self {
        Self {
            at,
            conversations,
            learned: Vec::new(),
            outdated: Vec::new(),
            ideas: Vec::new(),
            about_me: 0,
            note: Some(note.to_owned()),
        }
    }

    pub fn to_js(&self) -> Js {
        let pairs = |items: &[(String, String)], first: &str, second: &str| {
            Js::Arr(
                items
                    .iter()
                    .map(|(a, b)| Js::object([(first, Js::string(a)), (second, Js::string(b))]))
                    .collect(),
            )
        };
        let entries = vec![
            ("at".to_owned(), Js::Num(self.at as f64)),
            ("conversations".to_owned(), Js::number(self.conversations)),
            ("learned".to_owned(), pairs(&self.learned, "text", "where")),
            ("outdated".to_owned(), pairs(&self.outdated, "was", "now")),
            (
                "ideas".to_owned(),
                Js::Arr(self.ideas.iter().map(|idea| Js::string(idea)).collect()),
            ),
            ("aboutMe".to_owned(), Js::number(self.about_me)),
        ];
        Js::Obj(with_optional(
            entries,
            "note",
            self.note.as_deref().map(Js::string),
        ))
    }
}

/// What one capture call gives: its report, and the conversations to put back at the front of the
/// queue when a backup began while the model was answering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureOutcome {
    pub report: CaptureReport,
    pub requeue: Vec<CaptureBatch>,
}

/// Phase-1 state carried across the async model call in `captureCall` without holding locks.
pub(crate) struct CapturePendingAsk {
    pub(crate) started: u64,
    pub(crate) bot_id: String,
    pub(crate) bot_name: String,
    pub(crate) at: i64,
    pub(crate) today: String,
    pub(crate) conversations: Vec<CaptureBatch>,
    pub(crate) prompt: String,
}

pub(crate) enum CapturePrepareStep {
    Done(CaptureOutcome),
    Ask(CapturePendingAsk),
}

/// Phase-2 state carried into `organize` at the end of `captureCall`.
pub(crate) struct CapturePendingOrganize {
    pub(crate) started: u64,
    pub(crate) bot_id: String,
    pub(crate) bot_name: String,
    pub(crate) at: i64,
    pub(crate) added: usize,
    pub(crate) topics: usize,
    pub(crate) about_me: usize,
    pub(crate) thread_ids: Vec<String>,
}

pub(crate) enum CaptureAfterAskStep {
    Done(CaptureOutcome),
    NeedOrganize(CapturePendingOrganize),
}

/// Phase-1 state carried across the async model call in `organize` without holding locks.
pub(crate) struct OrganizePendingAsk {
    pub(crate) started: u64,
    pub(crate) bot_id: String,
    pub(crate) today: String,
    pub(crate) first: String,
    pub(crate) candidates: Vec<super::entries::MemoryEntryLine>,
    pub(crate) prompt: String,
}

pub(crate) enum OrganizePrepareStep {
    Done(usize),
    Ask(OrganizePendingAsk),
}

/// Non-blocking state carried across model calls during background `tidy`.
pub(crate) struct TidyPendingMain {
    pub(crate) started: u64,
    pub(crate) bot_id: String,
    pub(crate) at: i64,
    pub(crate) today: String,
    pub(crate) organized: usize,
    pub(crate) first: String,
    pub(crate) engine: bool,
    pub(crate) candidates_len: usize,
    pub(crate) prompt: Option<String>,
    pub(crate) note: Option<String>,
}

pub(crate) enum TidyMainPrepareStep {
    Stopped(TidyReport),
    Continue(TidyPendingMain),
}

pub(crate) struct TidyTopicsState {
    pub(crate) started: u64,
    pub(crate) bot_id: String,
    pub(crate) bot_name: String,
    pub(crate) at: i64,
    pub(crate) today: String,
    pub(crate) organized: usize,
    pub(crate) engine: bool,
    pub(crate) main_expired: usize,
    pub(crate) main_duplicates: usize,
    pub(crate) main_superseded: usize,
    pub(crate) main_deferred: usize,
    pub(crate) contradictions_checked: bool,
    pub(crate) note: Option<String>,
    pub(crate) topic_expired: usize,
    pub(crate) topic_duplicates: usize,
    pub(crate) topic_superseded: usize,
    pub(crate) topic_deferred: usize,
    pub(crate) topic_checks: usize,
    pub(crate) topics_deferred: usize,
    pub(crate) topic_cursor: Js,
    pub(crate) deadline: i64,
    pub(crate) topics: Vec<String>,
    pub(crate) next_index: usize,
}

pub(crate) struct TidyTopicAsk {
    pub(crate) topic: String,
    pub(crate) path: String,
    pub(crate) topic_before: String,
    pub(crate) candidates_len: usize,
    pub(crate) prompt: String,
    pub(crate) remaining_ms: i64,
}

pub(crate) enum TidyTopicStep {
    Finished,
    Ask(TidyTopicAsk),
}

/// What `fileCandidates` filed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Filed {
    added: usize,
    topics: usize,
    kept: Vec<(String, String)>,
}

/// `callBytes`.
fn call_bytes(batch: &CaptureBatch) -> usize {
    let (said, replied) = capture_size(&batch.turns);
    said + replied
}

/// `Waiting` (`server/memory-upkeep.ts:240-243`): a flushed chat waiting for its capture call.
/// `done` is whatever the caller of `capture` is answered through; a chat flushed by the buffer,
/// or put back after a backup began, has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting<T> {
    pub batch: CaptureBatch,
    pub done: Option<T>,
}

/// `takeCall` (`server/memory-upkeep.ts:489-504`): the first waiting batch, with its bot's other
/// waiting batches that fit in the same call (twelve turns, 24,000 bytes). `None` on an empty
/// queue.
pub fn take_call<T>(queue: &mut Vec<Waiting<T>>) -> Option<Vec<Waiting<T>>> {
    if queue.is_empty() {
        return None;
    }
    let first = queue.remove(0);
    let mut turns = first.batch.turns.len();
    let mut bytes = call_bytes(&first.batch);
    let bot_id = first.batch.bot_id.clone();
    let mut call = vec![first];
    let mut i = 0;
    while i < queue.len() {
        let size = call_bytes(&queue[i].batch);
        if queue[i].batch.bot_id == bot_id
            && turns + queue[i].batch.turns.len() <= CAPTURE_CALL_MAX_TURNS
            && bytes + size <= CAPTURE_CALL_MAX_BYTES
        {
            turns += queue[i].batch.turns.len();
            bytes += size;
            call.push(queue.remove(i));
        } else {
            i += 1;
        }
    }
    Some(call)
}

/// `dropQueued` (`server/memory-upkeep.ts:536-542`): a bot's waiting chats leave the queue; each
/// caller still waiting on one is answered "upkeep is off".
pub fn drop_queued<T>(
    queue: &mut Vec<Waiting<T>>,
    bot_id: &str,
    now_ms: i64,
) -> Vec<(T, CaptureReport)> {
    let mut answered = Vec::new();
    let mut i = queue.len();
    while i > 0 {
        i -= 1;
        if queue[i].batch.bot_id == bot_id
            && let Some(done) = queue.remove(i).done
        {
            answered.push((done, CaptureReport::empty(now_ms, "upkeep is off")));
        }
    }
    answered
}

struct Attributed<'a> {
    candidate: &'a Candidate,
    at: usize,
    about_me: bool,
}

/// `attribute` (`server/memory-upkeep.ts:399-411`): which conversation each item came from. With
/// several in one call and no valid "from", the guess is the one with the most said, and a guess
/// is used only where it cannot matter.
fn attribute<'a>(
    candidates: &'a [Candidate],
    conversations: &[CaptureBatch],
    still: &[bool],
) -> Vec<Attributed<'a>> {
    let owner: Vec<bool> = conversations
        .iter()
        .map(|conversation| {
            conversation
                .turns
                .iter()
                .all(|turn| turn.owner != Some(false))
        })
        .collect();
    let sizes: Vec<usize> = conversations
        .iter()
        .map(|conversation| capture_size(&conversation.turns).0)
        .collect();
    let most = sizes.iter().copied().max().unwrap_or(0);
    let guess = sizes.iter().position(|size| *size == most).unwrap_or(0);
    candidates
        .iter()
        .filter_map(|candidate| {
            let named = if conversations.len() == 1 {
                Some(0)
            } else {
                candidate
                    .from
                    .filter(|from| *from <= conversations.len() as f64)
                    .map(|from| from as usize - 1)
            };
            let sure = named.is_some();
            let at = named.unwrap_or(guess);
            if !still[at] || (!sure && !still.iter().all(|kept| *kept)) {
                return None;
            }
            // Only the owner's own words reach About me.
            Some(Attributed {
                candidate,
                at,
                about_me: candidate.about_user
                    && owner[at]
                    && (sure || owner.iter().all(|own| *own)),
            })
        })
        .collect()
}

/// The reports upkeep knows about and when they are written (`known`, `unsaved`, `open`,
/// `batched`, `record`, `flush` of `createMemoryUpkeep`): read once, written when the batch that
/// recorded them ends, so a tick over many bots writes once.
#[derive(Debug, Default)]
pub struct Upkeep {
    known: Option<UpkeepState>,
    unsaved: bool,
    open: Vec<OpenBatch>,
    batches: u64,
}

#[derive(Debug)]
struct OpenBatch {
    id: u64,
    dirty: bool,
    flush_while_open: bool,
}

impl Upkeep {
    pub fn new() -> Self {
        Self::default()
    }

    /// `loaded`: the state, read from `memory-upkeep.json` the first time.
    pub fn loaded(&mut self, data_dir: &Path) -> &mut UpkeepState {
        self.known
            .get_or_insert_with(|| UpkeepState::load(data_dir))
    }

    /// `flush`: writes the state if something was recorded since the last write. A failed write
    /// stays pending for the next flush.
    pub fn flush(&mut self, data_dir: &Path) {
        let Some(known) = self.known.as_ref().filter(|_| self.unsaved) else {
            return;
        };
        if !known.save(data_dir) {
            return;
        }
        self.unsaved = false;
        for batch in &mut self.open {
            batch.dirty = false;
        }
    }

    /// Starts a write batch (`batched` in `server/memory-upkeep.ts:307-323`). Pair with
    /// [`Self::end_batch`]. A capture's batch also writes while an outer tick batch is open
    /// (`flush_while_open = true`).
    pub(crate) fn begin_batch(&mut self, flush_while_open: bool) -> u64 {
        self.batches += 1;
        let id = self.batches;
        self.open.push(OpenBatch {
            id,
            dirty: false,
            flush_while_open,
        });
        id
    }

    /// Closes a write batch opened by [`Self::begin_batch`] and flushes if dirty.
    pub(crate) fn end_batch(&mut self, data_dir: &Path, id: u64) {
        if let Some(at) = self.open.iter().rposition(|batch| batch.id == id) {
            let batch = self.open.remove(at);
            if batch.dirty && (batch.flush_while_open || self.open.is_empty()) {
                self.flush(data_dir);
            }
        }
    }

    /// `batched`: one write for everything recorded inside `work`. A capture's batch also writes
    /// while an outer tick batch is open (`flush_while_open`).
    fn batched<T>(
        &mut self,
        cx: &mut Ctx<'_>,
        flush_while_open: bool,
        work: impl FnOnce(&mut Self, &mut Ctx<'_>) -> T,
    ) -> T {
        let id = self.begin_batch(flush_while_open);
        let out = work(self, cx);
        self.end_batch(cx.data_dir(), id);
        out
    }

    /// `record`: a patch to one bot's record. A step that was out when its bot was deleted leaves
    /// nothing behind.
    fn record(&mut self, cx: &mut Ctx<'_>, bot_id: &str, patch: Vec<(&str, Js)>) {
        if cx.host.bot(bot_id).is_none() {
            return;
        }
        let patch = patch
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect();
        self.loaded(cx.data_dir()).patch_bot(bot_id, patch);
        self.unsaved = true;
        if self.open.is_empty() {
            self.flush(cx.data_dir());
            return;
        }
        for batch in &mut self.open {
            batch.dirty = true;
        }
    }

    /// `loaded().bots[botId]?.core ?? []`, as `new Set(...)` walks it. `Err` where the original
    /// throws: a `core` that is neither a list nor text.
    fn core(&mut self, data_dir: &Path, bot_id: &str) -> Res<Vec<Js>> {
        match self.loaded(data_dir).bot_value(bot_id, "core") {
            None | Some(Js::Null) => Ok(Vec::new()),
            Some(Js::Arr(items)) => Ok(items.clone()),
            Some(Js::Str(text)) => Ok(text.chars().map(|c| Js::Str(c.to_string())).collect()),
            Some(_) => Err("core is not iterable".to_owned()),
        }
    }

    /// `fileCandidates` (`server/memory-upkeep.ts:347-392`): files items under one source label,
    /// with the step and thread (when there is one) on every journal row.
    fn file_candidates(
        &mut self,
        cx: &mut Ctx<'_>,
        bot_id: &str,
        candidates: &[Candidate],
        source: &str,
        via: &str,
        thread_id: Option<&str>,
    ) -> Res<Filed> {
        let before = cx.files.read_raw(bot_id, "MEMORY.md");
        let archive_before = cx.files.read_raw(bot_id, ARCHIVE_PATH);
        let fresh: Vec<Candidate> = new_candidates(candidates, before.as_deref().unwrap_or(""))
            .into_iter()
            .filter(|candidate| !is_forgotten(cx.data_dir(), &candidate.text))
            .collect();
        let mut filed = Filed::default();
        let mut by_topic: Vec<(String, Vec<&Candidate>)> = Vec::new();
        for candidate in &fresh {
            if let Some(topic) = candidate.topic.as_deref().filter(|topic| !topic.is_empty()) {
                match by_topic.iter_mut().find(|(name, _)| name == topic) {
                    Some((_, group)) => group.push(candidate),
                    None => by_topic.push((topic.to_owned(), vec![candidate])),
                }
                continue;
            }
            let update = MemoryUpdate {
                action: "append",
                text: Some(&candidate.text),
                old_text: None,
                until: candidate.until.as_deref(),
            };
            if cx
                .files
                .update_memory(bot_id, update, Some(source), cx.host.now_ms())?
                .ok()
            {
                filed.added += 1;
                filed
                    .kept
                    .push((candidate.text.clone(), "MEMORY.md".to_owned()));
            }
        }
        // The archive is journaled before MEMORY.md, so undoing the newest row brings moved entries back.
        let archive_after = cx.files.read_raw(bot_id, ARCHIVE_PATH);
        cx.journal(
            bot_id,
            ARCHIVE_PATH,
            via,
            thread_id,
            archive_before.as_deref(),
            archive_after.as_deref(),
        );
        if filed.added > 0 {
            let after = cx.files.read_raw(bot_id, "MEMORY.md");
            cx.journal(
                bot_id,
                "MEMORY.md",
                via,
                thread_id,
                before.as_deref(),
                after.as_deref(),
            );
        }
        let mut existing = existing_topics(cx.data_dir(), bot_id);
        for (wanted, group) in by_topic {
            let name = lookup(&existing, &wanted).unwrap_or(wanted);
            let path = format!("memory/{name}");
            let current = cx.files.read_raw(bot_id, &path);
            if current
                .as_ref()
                .is_some_and(|text| text.len() > TOPIC_MAX_BYTES)
            {
                continue;
            }
            let seen: HashSet<String> = notebook_identities(current.as_deref().unwrap_or(""))
                .into_iter()
                .collect();
            let unseen: Vec<&&Candidate> = group
                .iter()
                .filter(|candidate| !seen.contains(&fact_identity(&candidate.text)))
                .collect();
            let lines: Vec<String> = unseen
                .iter()
                .map(|candidate| {
                    cx.files.memory_entry(
                        &candidate.text,
                        Some(source),
                        cx.host.now_ms(),
                        candidate.until.as_deref(),
                    )
                })
                .collect();
            if lines.is_empty() {
                continue;
            }
            let mut aliases: Vec<String> = Vec::new();
            for alias in group
                .iter()
                .flat_map(|candidate| candidate.topic_aliases.iter().flatten())
            {
                if !aliases.contains(alias) {
                    aliases.push(alias.clone());
                }
            }
            let merged =
                merge_topic_text(current.as_deref(), &topic_title(&name), &aliases, &lines);
            if cx
                .files
                .write_memory_topic(bot_id, &name, &merged, cx.host.now_ms())
                .is_err()
            {
                continue;
            }
            let after = cx.files.read_raw(bot_id, &path);
            cx.journal(
                bot_id,
                &path,
                via,
                thread_id,
                current.as_deref(),
                after.as_deref(),
            );
            remember(&mut existing, &name);
            filed.topics += lines.len();
            filed.kept.extend(
                unseen
                    .iter()
                    .map(|candidate| (candidate.text.clone(), path.clone())),
            );
        }
        Ok(filed)
    }

    /// `captureCall` (`server/memory-upkeep.ts:414-486`) inside its batch: one model call for one
    /// bot's waiting chats, each read as its own conversation. `Err` where the original's promise
    /// rejects (a memory file could not be read or written).
    pub fn capture(&mut self, cx: &mut Ctx<'_>, batches: &[CaptureBatch]) -> Res<CaptureOutcome> {
        self.batched(cx, true, |upkeep, cx| upkeep.capture_call(cx, batches))
    }

    fn capture_call(&mut self, cx: &mut Ctx<'_>, batches: &[CaptureBatch]) -> Res<CaptureOutcome> {
        let pending = match self.capture_prepare(cx, batches)? {
            CapturePrepareStep::Done(outcome) => return Ok(outcome),
            CapturePrepareStep::Ask(pending) => pending,
        };
        let answer = cx
            .host
            .ask(&pending.bot_id, &pending.prompt, MODEL_TIMEOUT_MS);
        let org = match self.capture_after_ask(cx, pending, answer)? {
            CaptureAfterAskStep::Done(outcome) => return Ok(outcome),
            CaptureAfterAskStep::NeedOrganize(org) => org,
        };
        let organized = self.organize(cx, &org.bot_id)?;
        Ok(self.capture_finish(cx, org, organized))
    }

    pub(crate) fn capture_prepare(
        &mut self,
        cx: &mut Ctx<'_>,
        batches: &[CaptureBatch],
    ) -> Res<CapturePrepareStep> {
        let done = |report: CaptureReport| {
            Ok(CapturePrepareStep::Done(CaptureOutcome {
                report,
                requeue: Vec::new(),
            }))
        };
        let started = cx.host.generation();
        // The batch names where the facts go; the bot record says whose.
        let Some(id) = batches.first().map(|batch| batch.bot_id.clone()) else {
            return Err("no batch".to_owned());
        };
        let id = id.as_str();
        let bot = cx.host.bot(id);
        let at = cx.host.now_ms();
        let off = CaptureReport::empty(at, "upkeep is off");
        let Some(bot) = bot.filter(|bot| upkeep_enabled(Some(bot))) else {
            return done(off);
        };
        let mut conversations: Vec<CaptureBatch> = Vec::new();
        for batch in batches {
            match conversations
                .iter_mut()
                .find(|same| same.thread_id == batch.thread_id)
            {
                Some(same) => same.turns.extend(batch.turns.iter().cloned()),
                None => conversations.push(batch.clone()),
            }
        }
        let refused =
            CaptureReport::empty(at, "this conversation no longer feeds the bot's memory");
        conversations.retain(|conversation| cx.host.may_capture(id, &conversation.thread_id));
        if conversations.is_empty() {
            return done(refused);
        }
        if !cx.host.has_text_engine(id) {
            let report = CaptureReport::empty(at, NO_TEXT_ENGINE);
            self.record(cx, id, vec![("lastCapture", report.to_js())]);
            return done(report);
        }
        ensure_workspace(cx.data_dir(), id, None)?;
        let today = cx.files.today(cx.host.now_ms());
        let prompt = {
            let turns: Vec<&[CaptureTurn]> = conversations
                .iter()
                .map(|conversation| conversation.turns.as_slice())
                .collect();
            capture_prompt(&CapturePromptInput {
                bot_name: &bot.name,
                conversations: &turns,
                notebook: &cx.files.read_raw(id, "MEMORY.md").unwrap_or_default(),
                today: &today,
                topics: &memory_topic_index(cx.data_dir(), id),
            })
        };
        Ok(CapturePrepareStep::Ask(CapturePendingAsk {
            started,
            bot_id: id.to_owned(),
            bot_name: bot.name,
            at,
            today,
            conversations,
            prompt,
        }))
    }

    pub(crate) fn capture_after_ask(
        &mut self,
        cx: &mut Ctx<'_>,
        pending: CapturePendingAsk,
        answer: Option<String>,
    ) -> Res<CaptureAfterAskStep> {
        let CapturePendingAsk {
            started,
            bot_id,
            bot_name,
            at,
            today,
            conversations,
            ..
        } = pending;
        let id = bot_id.as_str();
        let off = CaptureReport::empty(at, "upkeep is off");
        let refused =
            CaptureReport::empty(at, "this conversation no longer feeds the bot's memory");
        let done = |report: CaptureReport| {
            Ok(CaptureAfterAskStep::Done(CaptureOutcome {
                report,
                requeue: Vec::new(),
            }))
        };
        if started != cx.host.generation() {
            return done(CaptureReport::empty(at, "upkeep stopped"));
        }
        let Some(answer) = answer else {
            let report = CaptureReport::empty(at, "The capture call did not answer in time.");
            self.record(cx, id, vec![("lastCapture", report.to_js())]);
            return done(report);
        };
        if cx.host.paused() {
            return Ok(CaptureAfterAskStep::Done(CaptureOutcome {
                report: CaptureReport::empty(at, "deferred until the backup finishes"),
                requeue: conversations,
            }));
        }
        // Re-read after the call; from here to the journal rows nothing else writes.
        if !cx.enabled(id) {
            return done(off);
        }
        let still: Vec<bool> = conversations
            .iter()
            .map(|conversation| cx.host.may_capture(id, &conversation.thread_id))
            .collect();
        if !still.iter().any(|kept| *kept) {
            return done(refused);
        }
        let candidates = parse_candidates(&answer, &today, capture_item_limit(conversations.len()));
        let filed: Vec<Attributed<'_>> = attribute(&candidates, &conversations, &still)
            .into_iter()
            .filter_map(|item| {
                let turns = &conversations[item.at].turns;
                if is_forgotten(cx.data_dir(), &item.candidate.text)
                    || !stated_in_conversation(item.candidate, turns, false)
                {
                    return None;
                }
                let about_me = item.about_me && stated_in_conversation(item.candidate, turns, true);
                Some(Attributed { about_me, ..item })
            })
            .collect();
        let mut added = 0;
        let mut topics = 0;
        for (i, conversation) in conversations.iter().enumerate() {
            let own: Vec<Candidate> = filed
                .iter()
                .filter(|item| item.at == i)
                .map(|item| item.candidate.clone())
                .collect();
            if own.is_empty() {
                continue;
            }
            let source = format!(
                "{} (noticed)",
                cx.host.source_label(id, &conversation.thread_id)
            );
            let result = self.file_candidates(
                cx,
                id,
                &own,
                &source,
                "capture",
                Some(&conversation.thread_id),
            )?;
            added += result.added;
            topics += result.topics;
        }
        let learned: Vec<String> = filed
            .iter()
            .filter(|item| item.about_me)
            .map(|item| item.candidate.text.clone())
            .collect();
        let about_me = if learned.is_empty() {
            0
        } else {
            cx.host.add_to_about_me(id, &bot_name, &learned)
        };
        let thread_ids = conversations
            .into_iter()
            .map(|conversation| conversation.thread_id)
            .collect();
        Ok(CaptureAfterAskStep::NeedOrganize(CapturePendingOrganize {
            started,
            bot_id,
            bot_name,
            at,
            added,
            topics,
            about_me,
            thread_ids,
        }))
    }

    pub(crate) fn capture_finish(
        &mut self,
        cx: &mut Ctx<'_>,
        pending: CapturePendingOrganize,
        organized: usize,
    ) -> CaptureOutcome {
        let CapturePendingOrganize {
            started,
            bot_id,
            bot_name,
            at,
            added,
            topics,
            about_me,
            thread_ids,
        } = pending;
        let id = bot_id.as_str();
        let report = CaptureReport {
            at,
            added,
            topics,
            about_me,
            organized: Some(organized),
            note: None,
        };
        if cx.cancelled(started) {
            return CaptureOutcome {
                report,
                requeue: Vec::new(),
            };
        }
        self.record(cx, id, vec![("lastCapture", report.to_js())]);
        if added > 0 || topics > 0 || about_me > 0 {
            cx.host.log(&format!(
                "memory upkeep: noticed {added} fact(s) for MEMORY.md, {topics} for topic files and {about_me} for About me — {bot_name} ({id}) from {}",
                thread_ids.join(", ")
            ));
        }
        CaptureOutcome {
            report,
            requeue: Vec::new(),
        }
    }

    /// `work` (`server/memory-upkeep.ts:506-525`) without its scheduling: drains the queue one
    /// capture call at a time and gives, for each call, the callers it answers and what it answers
    /// them: the call's report, or the error its promise rejects with. It stops, leaving the rest
    /// queued, once upkeep is stopped or paused.
    pub fn work<T>(
        &mut self,
        cx: &mut Ctx<'_>,
        queue: &mut Vec<Waiting<T>>,
    ) -> Vec<(Vec<T>, Res<CaptureReport>)> {
        let started = cx.host.generation();
        let mut out = Vec::new();
        while !cx.cancelled(started) {
            let Some(call) = take_call(queue) else {
                break;
            };
            let bot_id = call[0].batch.bot_id.clone();
            let (batches, callers): (Vec<CaptureBatch>, Vec<Option<T>>) = call
                .into_iter()
                .map(|entry| (entry.batch, entry.done))
                .unzip();
            let callers: Vec<T> = callers.into_iter().flatten().collect();
            match self.capture(cx, &batches) {
                Ok(outcome) => {
                    for (i, batch) in outcome.requeue.into_iter().enumerate() {
                        queue.insert(i, Waiting { batch, done: None });
                    }
                    out.push((callers, Ok(outcome.report)));
                }
                Err(error) => {
                    cx.host.log(&format!(
                        "memory upkeep: capture failed for {bot_id}: {error}"
                    ));
                    out.push((callers, Err(error)));
                }
            }
        }
        out
    }

    /// The files' part of `stop` (`server/memory-upkeep.ts:935-947`), to be run once the host has
    /// raised its generation and cleared its timers: every caller still queued is answered "kept
    /// for the next start", the queued chats and the ones the buffer still held (`buffered`) are
    /// saved to `memory-capture-pending.json`, and whatever was recorded is written.
    pub fn stop<T>(
        &mut self,
        cx: &mut Ctx<'_>,
        queue: &mut Vec<Waiting<T>>,
        buffered: Vec<CaptureBatch>,
    ) -> Vec<(T, CaptureReport)> {
        let now = cx.host.now_ms();
        let mut answered = Vec::new();
        let mut waiting = Vec::new();
        for entry in queue.drain(..) {
            if let Some(done) = entry.done {
                answered.push((done, CaptureReport::empty(now, "kept for the next start")));
            }
            waiting.push(entry.batch);
        }
        waiting.extend(buffered);
        save_pending(cx.data_dir(), &waiting);
        self.flush(cx.data_dir());
        answered
    }

    /// `organize` (`server/memory-upkeep.ts:554-624`): moves entries of `MEMORY.md` that are detail
    /// about one subject into topic files; the number moved.
    fn organize(&mut self, cx: &mut Ctx<'_>, bot_id: &str) -> Res<usize> {
        let pending = match self.organize_prepare(cx, bot_id)? {
            OrganizePrepareStep::Done(n) => return Ok(n),
            OrganizePrepareStep::Ask(pending) => pending,
        };
        let answer = cx
            .host
            .ask(&pending.bot_id, &pending.prompt, MODEL_TIMEOUT_MS);
        self.organize_apply(cx, pending, answer)
    }

    pub(crate) fn organize_prepare(
        &mut self,
        cx: &mut Ctx<'_>,
        bot_id: &str,
    ) -> Res<OrganizePrepareStep> {
        let started = cx.host.generation();
        if !cx.host.has_text_engine(bot_id) {
            return Ok(OrganizePrepareStep::Done(0));
        }
        let today = cx.files.today(cx.host.now_ms());
        let core: HashSet<String> = self
            .core(cx.data_dir(), bot_id)?
            .iter()
            .filter_map(Js::as_str)
            .map(str::to_owned)
            .collect();
        let first = cx.files.read_raw(bot_id, "MEMORY.md").unwrap_or_default();
        let candidates = organize_candidates(&first, &today, &core);
        if candidates.is_empty() {
            return Ok(OrganizePrepareStep::Done(0));
        }
        let prompt = organize_prompt(
            &candidates,
            &memory_topic_index(cx.data_dir(), bot_id),
            Some(&today),
        );
        Ok(OrganizePrepareStep::Ask(OrganizePendingAsk {
            started,
            bot_id: bot_id.to_owned(),
            today,
            first,
            candidates,
            prompt,
        }))
    }

    pub(crate) fn organize_apply(
        &mut self,
        cx: &mut Ctx<'_>,
        pending: OrganizePendingAsk,
        answer: Option<String>,
    ) -> Res<usize> {
        let OrganizePendingAsk {
            started,
            bot_id,
            today,
            first,
            candidates,
            ..
        } = pending;
        let bot_id = bot_id.as_str();
        let Some(answer) = answer.filter(|_| !cx.cancelled(started) && cx.enabled(bot_id)) else {
            return Ok(0);
        };
        let before = cx.files.read_raw(bot_id, "MEMORY.md").unwrap_or_default();
        if before != first {
            return Ok(0);
        }
        let Some(proposed) = parse_moves(&answer, &candidates) else {
            return Ok(0);
        };
        let moved: HashSet<usize> = proposed.iter().map(|mv| mv.entry.line).collect();
        let moves = &proposed[..proposed.len().min(MAX_MOVES)];
        let mut judged = self.core(cx.data_dir(), bot_id)?;
        judged.extend(
            candidates
                .iter()
                .filter(|entry| !moved.contains(&entry.line))
                .map(|entry| Js::Str(fact_identity(&entry.body))),
        );
        let mut unique: Vec<Js> = Vec::new();
        for item in judged {
            // A `Set` keeps one of each primitive; two objects are never the same value.
            if item.is_object_like() || !unique.contains(&item) {
                unique.push(item);
            }
        }
        let extra = unique.len().saturating_sub(MAX_CORE);
        unique.drain(..extra);
        self.record(cx, bot_id, vec![("core", Js::Arr(unique))]);
        if moves.is_empty() {
            return Ok(0);
        }
        let (_, by_topic) = apply_moves(&before, moves);
        let source_lines: Vec<&str> = before.split('\n').collect();
        let mut written: HashSet<usize> = HashSet::new();
        let mut existing = existing_topics(cx.data_dir(), bot_id);
        for (wanted, group) in &by_topic {
            let name = lookup(&existing, wanted).unwrap_or_else(|| wanted.clone());
            let path = format!("memory/{name}");
            let current = cx.files.read_raw(bot_id, &path);
            let seen: HashSet<String> = notebook_identities(current.as_deref().unwrap_or(""))
                .into_iter()
                .collect();
            let lines: Vec<String> = group
                .lines
                .iter()
                .filter(|line| !seen.contains(&line_fact_identity(line)))
                .cloned()
                .collect();
            let after = if lines.is_empty() {
                current.clone().unwrap_or_default()
            } else {
                merge_topic_text(
                    current.as_deref(),
                    &topic_title(&name),
                    &group.aliases,
                    &lines,
                )
            };
            if !lines.is_empty() {
                if let Err(error) =
                    cx.files
                        .write_memory_topic(bot_id, &name, &after, cx.host.now_ms())
                {
                    cx.host.log(&format!("memory upkeep: could not write {path}; kept its entries in MEMORY.md: {error}"));
                    continue;
                }
                let saved = cx.files.read_raw(bot_id, &path);
                cx.journal(
                    bot_id,
                    &path,
                    "organize",
                    None,
                    current.as_deref(),
                    saved.as_deref(),
                );
            }
            remember(&mut existing, &name);
            let saved_lines: Vec<&str> = after.split('\n').collect();
            let parsed = parse_memory_entries(&after);
            let dated: HashSet<usize> = parsed
                .iter()
                .flat_map(|entry| entry.line..entry.end)
                .collect();
            let undated: HashSet<String> = saved_lines
                .iter()
                .enumerate()
                .filter(|(line, _)| !dated.contains(line))
                .map(|(_, line)| line_fact_identity(line))
                .collect();
            for mv in moves.iter().filter(|mv| mv.topic == *wanted) {
                let entry = &mv.entry;
                let details = source_lines
                    [(entry.line + 1).min(source_lines.len())..entry.end.min(source_lines.len())]
                    .join("\n");
                let identity = fact_identity(&entry.body);
                let plain_note = entry.end == entry.line + 1
                    && entry.until.is_none()
                    && undated.contains(&identity);
                if plain_note
                    || parsed.iter().any(|saved| {
                        !saved.struck
                            && !is_expired(saved, &today)
                            && fact_identity(&saved.body) == identity
                            && saved.until == entry.until
                            && saved_lines[saved.line + 1..saved.end].join("\n") == details
                    })
                {
                    written.insert(entry.line);
                }
            }
        }
        if written.is_empty() {
            return Ok(0);
        }
        let kept: Vec<_> = moves
            .iter()
            .filter(|mv| written.contains(&mv.entry.line))
            .cloned()
            .collect();
        let (text, _) = apply_moves(&before, &kept);
        cx.files
            .write_memory_file(bot_id, &text, cx.host.now_ms())?;
        let after = cx.files.read_raw(bot_id, "MEMORY.md");
        cx.journal(
            bot_id,
            "MEMORY.md",
            "organize",
            None,
            Some(&before),
            after.as_deref(),
        );
        let count = written.len();
        let name = cx
            .host
            .bot(bot_id)
            .map_or_else(|| bot_id.to_owned(), |bot| bot.name);
        cx.host.log(&format!(
            "memory upkeep: moved {count} entr{} from MEMORY.md into topic files for {name}",
            if count == 1 { "y" } else { "ies" }
        ));
        Ok(count)
    }

    /// `appendArchive`.
    fn append_archive(&mut self, cx: &mut Ctx<'_>, bot_id: &str, archived: &[String]) -> Res<()> {
        let before = cx.files.read_raw(bot_id, ARCHIVE_PATH);
        cx.files
            .append_memory_archive(bot_id, archived, cx.host.now_ms())?;
        let after = cx.files.read_raw(bot_id, ARCHIVE_PATH);
        cx.journal(
            bot_id,
            ARCHIVE_PATH,
            "tidy",
            None,
            before.as_deref(),
            after.as_deref(),
        );
        Ok(())
    }

    /// `tidy` (`server/memory-upkeep.ts:741-747`) inside its batch: [`Self::run_tidy`].
    pub fn tidy(&mut self, cx: &mut Ctx<'_>, bot_id: &str) -> Res<TidyReport> {
        self.batched(cx, false, |upkeep, cx| upkeep.run_tidy(cx, bot_id))
    }

    /// `runTidy` (`server/memory-upkeep.ts:632-739`).
    fn run_tidy(&mut self, cx: &mut Ctx<'_>, bot_id: &str) -> Res<TidyReport> {
        let started = cx.host.generation();
        let bot = cx.host.bot(bot_id);
        let at = cx.host.now_ms();
        let today = cx.files.today(at);
        if cx.cancelled(started) || !upkeep_enabled(bot.as_ref()) {
            return Ok(tidy_stopped_report(at));
        }
        let bot_name = bot.map_or_else(|| bot_id.to_owned(), |b| b.name);
        ensure_workspace(cx.data_dir(), bot_id, None)?;
        let organized = self.organize(cx, bot_id)?;
        let pending = match self.tidy_main_prepare(cx, bot_id, started, at, today, organized) {
            TidyMainPrepareStep::Stopped(report) => return Ok(report),
            TidyMainPrepareStep::Continue(pending) => pending,
        };
        let main_answer = pending
            .prompt
            .as_deref()
            .map(|prompt| cx.host.ask(&pending.bot_id, prompt, MODEL_TIMEOUT_MS));
        let mut topics_state = match self.tidy_main_apply(cx, pending, &bot_name, main_answer)? {
            Ok(state) => state,
            Err(stopped) => return Ok(stopped),
        };
        loop {
            match self.tidy_next_topic(cx, &mut topics_state)? {
                TidyTopicStep::Finished => break,
                TidyTopicStep::Ask(ask) => {
                    let answer = cx
                        .host
                        .ask(&topics_state.bot_id, &ask.prompt, ask.remaining_ms);
                    if let Err(stopped) =
                        self.tidy_apply_topic_answer(cx, &mut topics_state, ask, answer)?
                    {
                        return Ok(stopped);
                    }
                }
            }
        }
        Ok(self.tidy_finish(cx, topics_state))
    }

    pub(crate) fn tidy_main_prepare(
        &mut self,
        cx: &mut Ctx<'_>,
        bot_id: &str,
        started: u64,
        at: i64,
        today: String,
        organized: usize,
    ) -> TidyMainPrepareStep {
        if cx.cancelled(started) || !cx.enabled(bot_id) {
            return TidyMainPrepareStep::Stopped(tidy_stopped_report(at));
        }
        let first = cx.files.read_raw(bot_id, "MEMORY.md").unwrap_or_default();
        let engine = cx.host.has_text_engine(bot_id);
        let candidates = contradiction_candidates(&first, &today);
        let mut prompt = None;
        let mut note = None;
        if !engine {
            note = Some(NO_TEXT_ENGINE.to_owned());
        } else if candidates.len() < MIN_ENTRIES_FOR_CONTRADICTIONS {
            note = Some(format!(
                "Contradictions are checked from {MIN_ENTRIES_FOR_CONTRADICTIONS} notes on."
            ));
        } else {
            prompt = Some(contradiction_prompt(&candidates));
        }
        TidyMainPrepareStep::Continue(TidyPendingMain {
            started,
            bot_id: bot_id.to_owned(),
            at,
            today,
            organized,
            first,
            engine,
            candidates_len: candidates.len(),
            prompt,
            note,
        })
    }

    pub(crate) fn tidy_main_apply(
        &mut self,
        cx: &mut Ctx<'_>,
        pending: TidyPendingMain,
        bot_name: &str,
        main_answer: Option<Option<String>>,
    ) -> Res<Result<TidyTopicsState, TidyReport>> {
        let TidyPendingMain {
            started,
            bot_id,
            at,
            today,
            organized,
            first,
            engine,
            candidates_len,
            mut note,
            ..
        } = pending;
        let mut contradictions: Vec<Contradiction> = Vec::new();
        let mut contradictions_checked = false;
        if let Some(answer) = main_answer {
            match answer {
                None => note = Some("The contradiction check did not answer in time.".to_owned()),
                Some(answer) => {
                    contradictions = parse_contradictions(&answer, candidates_len);
                    contradictions_checked = true;
                }
            }
        }
        if cx.cancelled(started) || !cx.enabled(&bot_id) {
            return Ok(Err(tidy_stopped_report(at)));
        }
        // Re-read after the call: if the notes changed, the model's line numbers are stale.
        let before = cx.files.read_raw(&bot_id, "MEMORY.md").unwrap_or_default();
        if before != first && !contradictions.is_empty() {
            contradictions.clear();
            note = Some(
                "The notes changed during the check; contradictions wait for the next tidy-up."
                    .to_owned(),
            );
        }
        let plan = plan_tidy(&before, &today, &contradictions, 0);
        if plan_changes(&plan) > 0 {
            let tidied = apply_tidy(&before, &plan, &today);
            // The archive is written first: a line is never out of MEMORY.md before it is in the archive.
            if !tidied.archived.is_empty() {
                self.append_archive(cx, &bot_id, &tidied.archived)?;
            }
            cx.files
                .write_memory_file(&bot_id, &tidied.text, cx.host.now_ms())?;
            let after = cx.files.read_raw(&bot_id, "MEMORY.md");
            cx.journal(
                &bot_id,
                "MEMORY.md",
                "tidy",
                None,
                Some(&before),
                after.as_deref(),
            );
        }
        let topic_cursor: Js = self
            .loaded(cx.data_dir())
            .bot_value(&bot_id, "topicCursor")
            .cloned()
            .unwrap_or(Js::Undefined);
        let deadline = cx.host.wall_ms() + MODEL_TIMEOUT_MS;
        let mut topics: Vec<String> = list_memory_topics(cx.data_dir(), &bot_id)
            .into_iter()
            .map(|topic| topic.name)
            .filter(|name| name != ARCHIVE_TOPIC)
            .collect();
        topics.sort_by(|a, b| locale_compare(a, b));
        let cursor_at = topics
            .iter()
            .position(|name| topic_cursor.as_str() == Some(name))
            .map_or(0, |at| at + 1);
        topics.rotate_left(cursor_at);
        Ok(Ok(TidyTopicsState {
            started,
            bot_id,
            bot_name: bot_name.to_owned(),
            at,
            today,
            organized,
            engine,
            main_expired: plan.expired.len(),
            main_duplicates: plan.duplicates.len(),
            main_superseded: plan.superseded.len(),
            main_deferred: plan.deferred,
            contradictions_checked,
            note,
            topic_expired: 0,
            topic_duplicates: 0,
            topic_superseded: 0,
            topic_deferred: 0,
            topic_checks: 0,
            topics_deferred: 0,
            topic_cursor,
            deadline,
            topics,
            next_index: 0,
        }))
    }

    pub(crate) fn tidy_next_topic(
        &mut self,
        cx: &mut Ctx<'_>,
        state: &mut TidyTopicsState,
    ) -> Res<TidyTopicStep> {
        while state.next_index < state.topics.len() {
            let topic = state.topics[state.next_index].clone();
            state.next_index += 1;
            let path = format!("memory/{topic}");
            let Some(topic_before) = cx.files.read_raw(&state.bot_id, &path) else {
                continue;
            };
            let topic_candidates = contradiction_candidates(&topic_before, &state.today);
            if state.engine && topic_candidates.len() >= 2 {
                let remaining = state.deadline - cx.host.wall_ms();
                if state.topic_checks >= MAX_TOPIC_CHECKS || remaining <= 0 {
                    state.topics_deferred += 1;
                } else {
                    state.topic_checks += 1;
                    state.topic_cursor = Js::string(&topic);
                    return Ok(TidyTopicStep::Ask(TidyTopicAsk {
                        topic,
                        path,
                        topic_before,
                        candidates_len: topic_candidates.len(),
                        prompt: contradiction_prompt(&topic_candidates),
                        remaining_ms: remaining,
                    }));
                }
            }
            self.apply_topic_plan(cx, state, &topic, &path, &topic_before, &[])?;
        }
        Ok(TidyTopicStep::Finished)
    }

    pub(crate) fn tidy_apply_topic_answer(
        &mut self,
        cx: &mut Ctx<'_>,
        state: &mut TidyTopicsState,
        ask: TidyTopicAsk,
        answer: Option<String>,
    ) -> Res<Result<(), TidyReport>> {
        if cx.cancelled(state.started) || !cx.enabled(&state.bot_id) {
            return Ok(Err(tidy_stopped_report(state.at)));
        }
        if cx.files.read_raw(&state.bot_id, &ask.path).as_deref() != Some(ask.topic_before.as_str())
        {
            state.topics_deferred += 1;
            return Ok(Ok(()));
        }
        let mut topic_contradictions: Vec<Contradiction> = Vec::new();
        match answer {
            Some(answer) => {
                topic_contradictions = parse_contradictions(&answer, ask.candidates_len);
                state.contradictions_checked = true;
                if state
                    .note
                    .as_deref()
                    .is_some_and(|note| note.starts_with("Contradictions are checked from"))
                {
                    state.note = None;
                }
            }
            None => state.topics_deferred += 1,
        }
        self.apply_topic_plan(
            cx,
            state,
            &ask.topic,
            &ask.path,
            &ask.topic_before,
            &topic_contradictions,
        )?;
        Ok(Ok(()))
    }

    fn apply_topic_plan(
        &mut self,
        cx: &mut Ctx<'_>,
        state: &mut TidyTopicsState,
        topic: &str,
        path: &str,
        topic_before: &str,
        topic_contradictions: &[Contradiction],
    ) -> Res<()> {
        let topic_plan = plan_tidy(topic_before, &state.today, topic_contradictions, 1);
        state.topic_superseded += topic_plan.superseded.len();
        state.topic_deferred += topic_plan.deferred;
        if plan_changes(&topic_plan) == 0 {
            return Ok(());
        }
        let tidied = apply_tidy(topic_before, &topic_plan, &state.today);
        if !tidied.archived.is_empty() {
            self.append_archive(cx, &state.bot_id, &tidied.archived)?;
        }
        cx.files
            .write_memory_topic(&state.bot_id, topic, &tidied.text, cx.host.now_ms())?;
        let after = cx.files.read_raw(&state.bot_id, path);
        cx.journal(
            &state.bot_id,
            path,
            "tidy",
            None,
            Some(topic_before),
            after.as_deref(),
        );
        state.topic_expired += topic_plan.expired.len();
        state.topic_duplicates += topic_plan.duplicates.len();
        Ok(())
    }

    pub(crate) fn tidy_finish(
        &mut self,
        cx: &mut Ctx<'_>,
        mut state: TidyTopicsState,
    ) -> TidyReport {
        if state.topics_deferred > 0 {
            let deferred = format!(
                "{} topic checks deferred because of the budget, a timeout or concurrent edits.",
                state.topics_deferred
            );
            state.note = Some(match state.note {
                Some(note) if !note.is_empty() => format!("{note} {deferred}"),
                _ => deferred,
            });
        }
        let report = TidyReport {
            at: state.at,
            expired: state.main_expired + state.topic_expired,
            duplicates: state.main_duplicates + state.topic_duplicates,
            superseded: state.main_superseded + state.topic_superseded,
            deferred: state.main_deferred + state.topic_deferred,
            organized: (state.organized > 0).then_some(state.organized),
            contradictions_checked: state.contradictions_checked,
            topic_checks: Some(state.topic_checks),
            topics_deferred: Some(state.topics_deferred),
            note: state.note.filter(|note| !note.is_empty()),
        };
        self.record(
            cx,
            &state.bot_id,
            vec![
                ("lastTidy", report.to_js()),
                ("topicCursor", state.topic_cursor),
            ],
        );
        if report.expired > 0
            || report.duplicates > 0
            || report.superseded > 0
            || state.organized > 0
        {
            cx.host.log(&format!(
                "memory upkeep: tidied {} — {} expired, {} duplicate(s), {} contradicted",
                state.bot_name, report.expired, report.duplicates, report.superseded
            ));
        }
        report
    }

    /// `dreamSince`: the chats since the last dream that answered; the first one looks back a week.
    fn dream_since(&mut self, data_dir: &Path, bot_id: &str, at: i64) -> f64 {
        match self.loaded(data_dir).bot_value(bot_id, "dreamedTo") {
            None | Some(Js::Null) => (at - DREAM_FIRST_LOOKBACK_MS) as f64,
            Some(value) => to_number(value),
        }
    }

    /// `dream` (`server/memory-upkeep.ts:826-835`) inside its batch: [`Self::run_dream`].
    pub fn dream(&mut self, cx: &mut Ctx<'_>, bot_id: &str) -> Res<DreamReport> {
        self.batched(cx, false, |upkeep, cx| upkeep.run_dream(cx, bot_id))
    }

    /// `runDream` (`server/memory-upkeep.ts:754-824`).
    fn run_dream(&mut self, cx: &mut Ctx<'_>, bot_id: &str) -> Res<DreamReport> {
        let started = cx.host.generation();
        let bot = cx.host.bot(bot_id);
        let at = cx.host.now_ms();
        let Some(bot) = bot.filter(|bot| !cx.cancelled(started) && upkeep_enabled(Some(bot)))
        else {
            return Ok(DreamReport::empty(
                at,
                "Memory upkeep is off or paused, so nothing was read.",
                0,
            ));
        };
        if !cx.host.can_dream() {
            return Ok(DreamReport::empty(at, "Dreaming is not available here.", 0));
        }
        if !cx.host.has_text_engine(bot_id) {
            let off = DreamReport::empty(at, NO_DREAM_ENGINE, 0);
            self.record(cx, bot_id, vec![("lastDream", off.to_js())]);
            return Ok(off);
        }
        let since = self.dream_since(cx.data_dir(), bot_id, at);
        let conversations = cx.host.conversations(bot_id, since);
        let count = conversations.len();
        if count < DREAM_MIN_CONVERSATIONS {
            let there = if count == 1 {
                "is 1".to_owned()
            } else {
                format!("are {count}")
            };
            let few = DreamReport::empty(
                at,
                &format!(
                    "A dream needs at least {DREAM_MIN_CONVERSATIONS} chats where you wrote since the last one; there {there}."
                ),
                count,
            );
            self.record(cx, bot_id, vec![("lastDream", few.to_js())]);
            return Ok(few);
        }
        ensure_workspace(cx.data_dir(), bot_id, None)?;
        let today = cx.files.today(cx.host.now_ms());
        let first = cx.files.read_raw(bot_id, "MEMORY.md").unwrap_or_default();
        let notebook = contradiction_candidates(&first, &today);
        let prompt = dream_prompt(
            &bot.name,
            &today,
            &conversations,
            &notebook,
            &memory_topic_index(cx.data_dir(), bot_id),
        );
        let answer = cx.host.ask(bot_id, &prompt, DREAM_TIMEOUT_MS);
        if cx.cancelled(started) || !cx.enabled(bot_id) {
            return Ok(DreamReport::empty(
                at,
                "Memory upkeep was stopped, switched off or paused during the dream; no changes were made.",
                count,
            ));
        }
        let Some(answer) = answer else {
            let late = DreamReport::empty(at, "The dream did not answer in time.", count);
            self.record(cx, bot_id, vec![("lastDream", late.to_js())]);
            return Ok(late);
        };
        let mut dreamt = parse_dream(&answer, count, notebook.len());
        dreamt.learned.retain(|item| {
            check_dream_facts(
                &item.text,
                &item.from,
                item.evidence.as_deref(),
                &conversations,
            ) && !is_forgotten(cx.data_dir(), &item.text)
        });
        dreamt.outdated.retain(|item| {
            check_dream_facts(
                &item.now,
                &item.from,
                item.evidence.as_deref(),
                &conversations,
            ) && !is_forgotten(cx.data_dir(), &item.now)
        });
        let source = format!("dream across {count} chats");
        // Re-read inside the write: if the notes changed after the prompt, its line numbers are stale.
        let before = cx.files.read_raw(bot_id, "MEMORY.md").unwrap_or_default();
        let mut outdated: Vec<(String, String)> = Vec::new();
        let stale = !dreamt.outdated.is_empty() && before != first;
        if !stale {
            for item in &dreamt.outdated {
                let entry = &notebook[item.line];
                let update = MemoryUpdate {
                    action: "supersede",
                    text: Some(&item.now),
                    old_text: Some(&entry.body),
                    until: None,
                };
                if cx
                    .files
                    .update_memory(bot_id, update, Some(&source), cx.host.now_ms())?
                    .ok()
                {
                    outdated.push((entry.body.clone(), item.now.clone()));
                }
            }
            if !outdated.is_empty() {
                let after = cx.files.read_raw(bot_id, "MEMORY.md");
                cx.journal(
                    bot_id,
                    "MEMORY.md",
                    "dream",
                    None,
                    Some(&before),
                    after.as_deref(),
                );
            }
        }
        let candidates: Vec<Candidate> = dreamt
            .learned
            .iter()
            .map(|item| Candidate {
                text: item.text.clone(),
                kind: CandidateKind::Preference,
                until: None,
                about_user: item.about_user,
                noted: false,
                topic: item.topic.clone(),
                topic_aliases: item.topic_aliases.clone(),
                from: None,
                evidence: None,
            })
            .collect();
        let kept = if candidates.is_empty() {
            Vec::new()
        } else {
            self.file_candidates(cx, bot_id, &candidates, &source, "dream", None)?
                .kept
        };
        let about_user: Vec<String> = dreamt
            .learned
            .iter()
            .filter(|item| item.about_user)
            .map(|item| item.text.clone())
            .collect();
        let about_me = if about_user.is_empty() {
            0
        } else {
            cx.host.add_to_about_me(bot_id, &bot.name, &about_user)
        };
        let done = DreamReport {
            at,
            conversations: count,
            learned: kept,
            outdated,
            ideas: dreamt.ideas.into_iter().map(|idea| idea.text).collect(),
            about_me,
            note: stale.then(|| {
                "The notes changed during the dream, so outdated notes wait for the next one."
                    .to_owned()
            }),
        };
        self.record(
            cx,
            bot_id,
            vec![
                ("lastDream", done.to_js()),
                ("dreamedTo", Js::Num(at as f64)),
            ],
        );
        cx.host.log(&format!(
            "memory upkeep: {} ({bot_id}) dreamt over {count} chats — {} learned, {} updated, {} idea(s), {about_me} for About me",
            bot.name,
            done.learned.len(),
            done.outdated.len(),
            done.ideas.len()
        ));
        Ok(done)
    }

    /// `due` (`server/memory-upkeep.ts:845-850`): a tidy is due once a local day, from the tidy
    /// hour on.
    pub fn due(&mut self, cx: &Ctx<'_>, bot_id: &str) -> bool {
        let now = cx.host.now_ms();
        if local_hour(now, cx.files.tz) < cx.host.tidy_hour() {
            return false;
        }
        let today = cx.files.today(now);
        match at_of(self.loaded(cx.data_dir()).bot_value(bot_id, "lastTidy")) {
            At::Missing => true,
            At::Function => false,
            At::Value(last) => !last.truthy() || js_day(date_ms(Some(last)), cx.files.tz) < today,
        }
    }

    /// `dreamDue` (`server/memory-upkeep.ts:837-843`): the one dreamer dreams once a local day,
    /// from the tidy hour on, when enough chats came since its last dream.
    pub fn dream_due(&mut self, cx: &mut Ctx<'_>, bot_id: &str) -> bool {
        let now = cx.host.now_ms();
        if cx.host.dreamer().as_deref() != Some(bot_id)
            || !cx.host.can_dream()
            || local_hour(now, cx.files.tz) < cx.host.tidy_hour()
        {
            return false;
        }
        let today = cx.files.today(now);
        let last = self.loaded(cx.data_dir()).bot_value(bot_id, "lastDream");
        if last.is_some_and(Js::truthy) {
            let at = match at_of(last) {
                At::Value(at) => date_ms(Some(at)),
                At::Missing | At::Function => None,
            };
            if js_day(at, cx.files.tz) >= today {
                return false;
            }
        }
        let since = self.dream_since(cx.data_dir(), bot_id, now);
        cx.host.conversations(bot_id, since).len() >= DREAM_MIN_CONVERSATIONS
    }

    /// `tick` (`server/memory-upkeep.ts:852-876`): for each bot that is on and not in a turn, the
    /// tidy that is due and then the dream that is due, all in one batch (one write of the state).
    pub fn tick(&mut self, cx: &mut Ctx<'_>) {
        let started = cx.host.generation();
        if cx.cancelled(started) {
            return;
        }
        self.batched(cx, false, |upkeep, cx| {
            for bot in cx.host.bots() {
                if cx.cancelled(started) {
                    return;
                }
                if !upkeep_enabled(Some(&bot)) || cx.host.busy(&bot.id) {
                    continue;
                }
                if upkeep.due(cx, &bot.id)
                    && let Err(error) = upkeep.tidy(cx, &bot.id)
                {
                    cx.host.log(&format!(
                        "memory upkeep: tidy failed for {}: {error}",
                        bot.id
                    ));
                }
                if cx.cancelled(started) {
                    return;
                }
                if cx.host.busy(&bot.id) || !upkeep.dream_due(cx, &bot.id) {
                    continue;
                }
                if let Err(error) = upkeep.dream(cx, &bot.id) {
                    cx.host.log(&format!(
                        "memory upkeep: dream failed for {}: {error}",
                        bot.id
                    ));
                }
            }
        });
    }

    /// `ideas` (`server/memory-upkeep.ts:902-905`): the last dream's ideas while they are fresh,
    /// with how many chats it read, as `{ ideas, conversations }`.
    pub fn ideas(&mut self, cx: &Ctx<'_>, bot_id: &str) -> Js {
        let now = cx.host.now_ms() as f64;
        let last = self
            .loaded(cx.data_dir())
            .bot_value(bot_id, "lastDream")
            .filter(|last| last.truthy());
        let at = match at_of(last) {
            At::Value(at) => to_number(at),
            At::Missing | At::Function => f64::NAN,
        };
        match last.filter(|_| now - at < IDEAS_FOR_MS) {
            Some(last) => Js::object([
                ("ideas", last.get("ideas").cloned().unwrap_or(Js::Undefined)),
                (
                    "conversations",
                    last.get("conversations").cloned().unwrap_or(Js::Undefined),
                ),
            ]),
            None => Js::object([
                ("ideas", Js::Arr(Vec::new())),
                ("conversations", Js::Num(0.0)),
            ]),
        }
    }

    /// `status` (`server/memory-upkeep.ts:906-909`): the last reports this bot has, and whether
    /// its engine can make the model calls.
    pub fn status(&mut self, cx: &Ctx<'_>, bot_id: &str) -> Js {
        let mut entries = Vec::new();
        for key in ["lastTidy", "lastCapture", "lastDream"] {
            if let Some(value) = self
                .loaded(cx.data_dir())
                .bot_value(bot_id, key)
                .filter(|value| value.truthy())
            {
                entries.push((key.to_owned(), value.clone()));
            }
        }
        entries.push((
            "modelSteps".to_owned(),
            Js::Bool(cx.host.has_text_engine(bot_id)),
        ));
        Js::Obj(entries)
    }

    /// The files' part of `forgetBot` (`server/memory-upkeep.ts:889-898`): the bot's saved turns
    /// leave the pending file and its record leaves the state file.
    pub fn forget_bot(&mut self, data_dir: &Path, bot_id: &str) {
        drop_pending(data_dir, bot_id);
        if !self.loaded(data_dir).forget_bot(bot_id) {
            return;
        }
        self.unsaved = true;
        self.flush(data_dir);
    }
}

/// `new Map(listMemoryTopics(botId).map((topic) => [topic.name.toLowerCase(), topic.name]))`.
fn existing_topics(data_dir: &Path, bot_id: &str) -> Vec<(String, String)> {
    let mut map: Vec<(String, String)> = Vec::new();
    for topic in list_memory_topics(data_dir, bot_id) {
        remember(&mut map, &topic.name);
    }
    map
}

fn lookup(existing: &[(String, String)], wanted: &str) -> Option<String> {
    existing
        .iter()
        .find(|(lower, _)| lower == wanted)
        .map(|(_, name)| name.clone())
}

fn remember(existing: &mut Vec<(String, String)>, name: &str) {
    let lower = name.to_lowercase();
    match existing.iter_mut().find(|(key, _)| *key == lower) {
        Some(slot) => slot.1 = name.to_owned(),
        None => existing.push((lower, name.to_owned())),
    }
}

/// `name.replace(/\.md$/, "").replace(/-/g, " ")`.
fn topic_title(name: &str) -> String {
    name.strip_suffix(".md").unwrap_or(name).replace('-', " ")
}

/// What `record.at` reads as when `record` is a saved report.
enum At<'a> {
    /// `undefined`: no report, or one without an `at`.
    Missing,
    /// The report is text or a list, whose `at` is the built-in method: truthy, and no date.
    Function,
    Value(&'a Js),
}

fn at_of(record: Option<&Js>) -> At<'_> {
    match record {
        Some(Js::Str(_) | Js::Arr(_)) => At::Function,
        Some(record) => record.get("at").map_or(At::Missing, At::Value),
        None => At::Missing,
    }
}

/// `Number(value)` for a value read from the state file. NOT ported: a list or an object, which
/// is `NaN` here (JavaScript reads `[]` as 0 and `[5]` as 5).
fn to_number(value: &Js) -> f64 {
    match value {
        Js::Null => 0.0,
        Js::Bool(flag) => f64::from(u8::from(*flag)),
        Js::Num(n) => *n,
        Js::Str(text) => openmausbot_runtime::js::to_number(text).unwrap_or(f64::NAN),
        Js::Arr(_) | Js::Obj(_) | Js::Undefined => f64::NAN,
    }
}

/// `new Date(value).getTime()`; `None` is an invalid date. NOT ported: text (and a list, which
/// becomes text), which V8 would try to parse as a date; here it is never a date.
fn date_ms(value: Option<&Js>) -> Option<f64> {
    let ms = match value? {
        Js::Null => 0.0,
        Js::Bool(flag) => f64::from(u8::from(*flag)),
        Js::Num(n) => *n,
        Js::Str(_) | Js::Arr(_) | Js::Obj(_) | Js::Undefined => return None,
    };
    (ms.is_finite() && ms.abs() <= 8.64e15).then(|| ms.trunc())
}

/// `memoryDate(new Date(ms))`: the local day, the year not padded, and `NaN-NaN-NaN` for an
/// invalid date. NOT ported: a date outside the years jiff holds (-9999 to 9999), also
/// `NaN-NaN-NaN` here.
fn js_day(ms: Option<f64>, tz: &jiff::tz::TimeZone) -> String {
    let zoned = ms
        .and_then(|ms| jiff::Timestamp::from_millisecond(ms as i64).ok())
        .map(|stamp| stamp.to_zoned(tz.clone()));
    match zoned {
        Some(z) => format!("{}-{:02}-{:02}", z.year(), z.month(), z.day()),
        None => "NaN-NaN-NaN".to_owned(),
    }
}

/// `now.getHours()` in the server's zone.
pub fn local_hour(now_ms: i64, tz: &jiff::tz::TimeZone) -> i64 {
    jiff::Timestamp::from_millisecond(now_ms)
        .map(|stamp| i64::from(stamp.to_zoned(tz.clone()).hour()))
        .unwrap_or(0)
}
