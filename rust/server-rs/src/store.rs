//! The bots, their threads and their transcripts: a port of the parts of `server/store.ts`,
//! `server/registry-store.ts`, `server/default-bot.ts`, `server/store-forks.ts`, `server/task-record.ts`
//! and `server/thread-history.ts` that a personal, self-hosted place uses for plain conversations.
//!
//! Records are JavaScript-shaped objects (`crate::js`), saved as `bots.json` and `messages.db` in the
//! original's own layout. Every change is announced the way `store.onChange` in `server/index.ts`
//! announces it, in the same order, on the event hub.
//!
//! Not here yet: rooms (groups), departments, projects, Team Cloud sharing, stand-ins, tool scopes.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use openmausbot_runtime::hub::{Event, EventHub};
use openmausbot_storage::StorageError;
use openmausbot_storage::db::{MessageDb, NOTIFICATION_LOG_LIMIT, NotificationEntry};
use openmausbot_storage::history::History;
use openmausbot_storage::message::Message;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::js::{
    Obj, assign, clean, clean_bot_obj, clean_bot_value, delete, get, get_bool, get_i64, get_str,
    is_undefined, new_id, now_ms, obj, stringify, stringify_raw, trim, truthy, undefined, without,
};
use crate::redact::redact_bot_authored;
use crate::visibility::{StoredVisibility, VisibleSet};
use crate::words;

pub type Res<T> = Result<T, String>;

fn fail<E: std::fmt::Display>(error: E) -> String {
    error.to_string()
}

/// `TASK_PATCH_FIELDS`: what `patchTask` may set, in the order it sets them.
const TASK_PATCH_FIELDS: [&str; 29] = [
    "title",
    "projectId",
    "modelSelection",
    "approvalMode",
    "autoApprove",
    "alwaysAllow",
    "unread",
    "lastReadMessageId",
    "rewound",
    "archivedAt",
    "pinned",
    "pinnedMessageId",
    "resumeCursors",
    "lastInstanceId",
    "cwd",
    "routineRunId",
    "surface",
    "surfaceSource",
    "snoozedUntil",
    "link",
    "linkAuto",
    "appliedCompactionId",
    "contextFloor",
    "lastContextModel",
    "usage",
    "setupRequest",
    "botApi",
    "botApiAsOwner",
    "outside",
];

/// `ACTIVITY_BUSY`.
fn activity_is_busy(activity: &str) -> bool {
    matches!(activity, "working" | "waiting-on-you" | "no-signal")
}

/// `soulHash`.
pub fn soul_hash(soul: &str) -> String {
    Sha256::digest(soul.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `isProjectEmoji(value)` (`server/store.ts:75-78`): one Unicode emoji (including composed forms,
/// flags, keycaps, skin-tone modifiers on modifier bases, and ZWJ sequences), at most 64 UTF-16
/// code units, rejecting plain text and lone components.
pub fn is_project_emoji(value: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    if value.is_empty() || crate::js::utf16_len(value) > 64 {
        return false;
    }
    if unicode_segmentation::UnicodeSegmentation::graphemes(value, true).count() != 1 {
        return false;
    }
    let re = RE.get_or_init(|| {
        regex::Regex::new(concat!(
            r"^(?:",
            r"[\x{1F1E6}-\x{1F1FF}]{2}",
            r"|[0-9#*]\x{FE0F}\x{20E3}",
            r"|\x{1F3F4}[\x{E0020}-\x{E007E}]+\x{E007F}",
            r"|(?:(?:\p{Emoji_Modifier_Base}\p{Emoji_Modifier}|(?:\p{Extended_Pictographic}|[\p{Emoji}&&[^\p{Emoji_Component}]])\x{FE0F}?)(?:\x{200D}(?:\p{Emoji_Modifier_Base}\p{Emoji_Modifier}|(?:\p{Extended_Pictographic}|[\p{Emoji}&&[^\p{Emoji_Component}]])\x{FE0F}?))*)",
            r")$"
        ))
        .expect("project emoji regex")
    });
    re.is_match(value)
}

/// `movesThreadToTop`.
fn moves_thread_to_top(message: &Obj) -> bool {
    if get_str(message, "role") == Some("user") {
        !truthy(get(message, "peerAsk"))
    } else {
        get_str(message, "kind") == Some("text")
            && (get_bool(message, "turnTerminal") || !truthy(get(message, "turnId")))
    }
}

#[derive(Debug, Default)]
pub struct ThreadState {
    pub messages: Vec<Obj>,
    pub active_leaf_id: Option<String>,
}

/// A page of a conversation; `has_more` is absent when the whole conversation was asked for.
#[derive(Debug, Clone, Default)]
pub struct Page {
    pub messages: Vec<Obj>,
    pub has_more: Option<bool>,
    pub active_leaf_id: Option<String>,
}

pub struct DeletedTasks {
    pub deleted: Vec<String>,
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetBotsSectionRefusal {
    Unavailable,
    ChiefConflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateTeamMembersRefusal {
    Unavailable,
    ChiefConflict,
    MembershipChanged,
}

pub struct Store {
    pub data_dir: PathBuf,
    pub bots: Vec<Obj>,
    pub hub: EventHub,
    /// `{instanceId, model}` a new bot starts with.
    pub default_selection: Obj,
    pub language: String,
    /// Who the place's person is, for a greeting (`cfg.profile?.name`).
    pub person: Option<String>,
    /// A send accepted for a thread whose task is not marked busy yet (`directTurnDispatchClaims`).
    pub dispatch_claims: HashSet<String>,
    threads: HashMap<String, ThreadState>,
    pub(crate) db: MessageDb,
    /// Last time `messages.db` existence was checked on disk (`FILE_RECHECK_MS`, `server/message-db.ts:35`).
    db_checked_at: std::time::Instant,
    legacy_activities: HashMap<String, String>,
    /// The open thread each bot's last frame carried a page of (`sentThreads`).
    sent_threads: HashMap<String, String>,
    /// Who opened each conversation (`thread-starters.json`).
    thread_starters: crate::thread_starters::ThreadStarters,
    /// Off while the place is seeded at start, as the original seeds before anything listens.
    publishing: bool,
}

pub(crate) fn write_atomic(path: &Path, contents: &str) -> Res<()> {
    write_atomic_inner(path, contents, 0o600, false)
}

pub(crate) fn write_atomic_mode(path: &Path, contents: &str, mode: u32) -> Res<()> {
    write_atomic_inner(path, contents, mode, true)
}

fn write_atomic_inner(path: &Path, contents: &str, mode: u32, create_parent: bool) -> Res<()> {
    if create_parent && let Some(parent) = path.parent() {
        let mut dir_builder = std::fs::DirBuilder::new();
        dir_builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir_builder.mode(0o700);
        }
        dir_builder.create(parent).map_err(fail)?;
    }
    let tmp = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let written = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.map_err(fail)
}

fn tasks_of(bot: &Obj) -> &[Value] {
    bot.get("tasks")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn task_of<'a>(bot: &'a Obj, thread_id: &str) -> Option<&'a Obj> {
    tasks_of(bot)
        .iter()
        .filter_map(Value::as_object)
        .find(|task| get_str(task, "threadId") == Some(thread_id))
}

fn task_of_mut<'a>(bot: &'a mut Obj, thread_id: &str) -> Option<&'a mut Obj> {
    bot.get_mut("tasks")?
        .as_array_mut()?
        .iter_mut()
        .filter_map(Value::as_object_mut)
        .find(|task| get_str(task, "threadId") == Some(thread_id))
}

/// `taskCountsAsBotUnread`.
fn any_task_unread(bot: &Obj) -> bool {
    tasks_of(bot)
        .iter()
        .filter_map(Value::as_object)
        .any(|task| truthy(get(task, "unread")) && !truthy(get(task, "routineRunId")))
}

/// `mirrorActiveTask`.
fn mirror_active_task(bot: &mut Obj, task: &Obj) {
    bot.insert(
        "threadId".into(),
        task.get("threadId").cloned().unwrap_or(Value::Null),
    );
    bot.insert(
        "resumeCursors".into(),
        task.get("resumeCursors")
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    bot.insert(
        "rewound".into(),
        task.get("rewound").cloned().unwrap_or_else(undefined),
    );
    bot.insert(
        "pinnedMessageId".into(),
        task.get("pinnedMessageId")
            .cloned()
            .unwrap_or_else(undefined),
    );
}

/// `persistedBot`: live state (busy, activity, a turn's start) is never saved; stored raw
/// `visibility` is preserved verbatim without running sentinel stripping on it.
fn persisted_bot(bot: &Obj) -> Value {
    let mut saved = without(bot, &["busy", "activity"]);
    if let Some(Value::Array(tasks)) = saved.get_mut("tasks") {
        for task in tasks.iter_mut().filter_map(Value::as_object_mut) {
            for key in ["busy", "activity", "turnStartedAt"] {
                delete(task, key);
            }
            if task.contains_key("pinned") && task.get("pinned") != Some(&Value::Bool(true)) {
                delete(task, "pinned");
            }
        }
    }
    clean_bot_value(&saved)
}

/// A record as its row holds it: `JSON.stringify(message)`.
fn stored(message: &Obj) -> Res<Message> {
    Message::from_stored(stringify(&Value::Object(message.clone()))).map_err(fail)
}

impl Store {
    /// Opens the data folder, loads what is saved there, and makes sure the place has had its MausBot.
    pub fn open(
        data_dir: PathBuf,
        hub: EventHub,
        default_selection: Obj,
        language: String,
        person: Option<String>,
    ) -> Res<Self> {
        let mut dir_builder = std::fs::DirBuilder::new();
        dir_builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir_builder.mode(0o700);
        }
        dir_builder.create(&data_dir).map_err(fail)?;
        let db = MessageDb::open(data_dir.join("messages.db")).map_err(fail)?;
        let thread_starters =
            crate::thread_starters::ThreadStarters::open(data_dir.join("thread-starters.json"));
        let bots_file = data_dir.join("bots.json");
        let fresh = !bots_file.exists();
        let mut store = Self {
            data_dir,
            bots: Vec::new(),
            hub,
            default_selection,
            language,
            person,
            dispatch_claims: HashSet::new(),
            threads: HashMap::new(),
            db,
            db_checked_at: std::time::Instant::now(),
            legacy_activities: HashMap::new(),
            sent_threads: HashMap::new(),
            thread_starters,
            publishing: false,
        };
        if fresh {
            store.write_fresh_markers()?;
        } else {
            // An unreadable bots.json must never read as "every bot was deleted".
            let text = std::fs::read_to_string(&bots_file)
                .map_err(|e| format!("bots.json could not be read: {e}"))?;
            let parsed: Value = serde_json::from_str(&text)
                .map_err(|e| format!("bots.json could not be read: {e}"))?;
            store.bots = parsed
                .as_array()
                .ok_or("bots.json is not a list")?
                .iter()
                .cloned()
                .map(obj)
                .collect();
            store.load_saved_bots()?;
        }
        if store.bots.is_empty() {
            store.create_default_bot()?;
        }
        store.ensure_default_bot()?;
        store.remember_sections_initial();
        store.sent_threads = store
            .bots
            .iter()
            .filter_map(|bot| {
                Some((
                    get_str(bot, "id")?.to_owned(),
                    get_str(bot, "threadId")?.to_owned(),
                ))
            })
            .collect();
        store.publishing = true;
        Ok(store)
    }

    /// The notes a new place starts with: its data is already in today's shape, so the one-time repairs
    /// of older shapes have nothing to do here (the original writes the same notes on a new place).
    fn write_fresh_markers(&self) -> Res<()> {
        let note = |name: &str, text: &str| write_atomic(&self.data_dir.join(name), text);
        note(
            "data-format.json",
            &format!(
                "{{\n  \"format\": 1,\n  \"writtenBy\": \"0.1.177\",\n  \"writtenAt\": \"{}\"\n}}\n",
                crate::js::iso(now_ms())
            ),
        )?;
        note(
            "always-allow-recovered",
            &format!("{{\"recoveredAt\":{}}}", now_ms()),
        )?;
        note(
            "asked-at-filled",
            "Threads from before askedAt have it from the lines people wrote there.\n",
        )?;
        note(
            "legacy-work-threads-follow-bot",
            "Work threads saved at Ask before Full access was the default follow their bot.\n",
        )?;
        note(
            "thread-model-copies-cleared",
            "Threads follow their bot's model; the copies older builds made are cleared.\n",
        )
    }

    /// What the original's constructor does to bots read from `bots.json`.
    fn load_saved_bots(&mut self) -> Res<()> {
        let mut migrated = false;
        for index in 0..self.bots.len() {
            let id = get_str(&self.bots[index], "id").unwrap_or("").to_owned();
            let bot = &mut self.bots[index];
            bot.insert("busy".into(), Value::Bool(false));
            bot.insert("activity".into(), json!("idle"));
            if !bot.get("soul").is_some_and(Value::is_string) {
                bot.insert("soul".into(), json!(""));
                migrated = true;
            }
            let hash = soul_hash(get_str(bot, "soul").unwrap_or(""));
            if get_str(bot, "soulHash") != Some(hash.as_str()) {
                bot.insert("soulHash".into(), json!(hash));
                migrated = true;
            }
            let soul = get_str(bot, "soul").unwrap_or("").to_owned();
            if !self.soul_file(&id).exists() {
                let _ = self.write_soul_mirror(&id, &soul);
            }
        }
        for index in 0..self.bots.len() {
            let thread_id = get_str(&self.bots[index], "threadId")
                .unwrap_or("")
                .to_owned();
            if !self.bots[index].get("tasks").is_some_and(Value::is_array) {
                self.bots[index].insert("tasks".into(), json!([]));
            }
            if task_of(&self.bots[index], &thread_id).is_none() {
                let title = self
                    .first_user_line(&thread_id)?
                    .unwrap_or_else(|| words::UNTITLED_TASK.to_owned());
                let bot = &mut self.bots[index];
                let created_at = bot.get("createdAt").cloned().unwrap_or(json!(0));
                let active = json!({
                    "threadId": thread_id, "title": title, "createdAt": created_at, "updatedAt": created_at,
                    "resumeCursors": bot.get("resumeCursors").cloned().unwrap_or_else(|| json!({})),
                });
                if let Some(Value::Array(tasks)) = bot.get_mut("tasks") {
                    tasks.insert(0, active);
                }
                migrated = true;
            }
            let bot = &mut self.bots[index];
            let (bot_cursors, bot_unread) = (
                bot.get("resumeCursors").cloned(),
                bot.get("unread").cloned(),
            );
            let (bot_rewound, bot_pinned) = (
                bot.get("rewound").cloned(),
                bot.get("pinnedMessageId").cloned(),
            );
            if let Some(Value::Array(tasks)) = bot.get_mut("tasks") {
                for task in tasks.iter_mut().filter_map(Value::as_object_mut) {
                    let active = get_str(task, "threadId") == Some(thread_id.as_str());
                    if !truthy(task.get("resumeCursors")) {
                        let cursors = if active {
                            bot_cursors.clone().unwrap_or_else(|| json!({}))
                        } else {
                            json!({})
                        };
                        task.insert("resumeCursors".into(), cursors);
                        migrated = true;
                    }
                    if get(task, "unread").is_none() {
                        task.insert(
                            "unread".into(),
                            Value::Bool(active && truthy(bot_unread.as_ref())),
                        );
                        migrated = true;
                    }
                    if truthy(get(task, "routineRunId")) && truthy(get(task, "unread")) {
                        task.insert("unread".into(), Value::Bool(false));
                        migrated = true;
                    }
                    if active {
                        for (key, from_bot) in
                            [("rewound", &bot_rewound), ("pinnedMessageId", &bot_pinned)]
                        {
                            if get(task, key).is_none()
                                && let Some(value) =
                                    from_bot.as_ref().filter(|value| !is_undefined(value))
                            {
                                task.insert(key.into(), value.clone());
                                migrated = true;
                            }
                        }
                    }
                    if ["busy", "activity", "turnStartedAt"]
                        .iter()
                        .any(|key| get(task, key).is_some())
                    {
                        migrated = true;
                    }
                    task.insert("busy".into(), Value::Bool(false));
                    task.insert("activity".into(), json!("idle"));
                    task.insert("turnStartedAt".into(), undefined());
                }
            }
            if let Some(active) = task_of(bot, &thread_id).cloned() {
                mirror_active_task(bot, &active);
            }
        }
        if self.repair_thread_updated_ats()? {
            migrated = true;
        }
        if migrated {
            self.save_bots()?;
        }
        Ok(())
    }

    /// `repairThreadUpdatedAts`: each thread's stamps from its newest stored message, never backwards.
    fn repair_thread_updated_ats(&mut self) -> Res<bool> {
        let mut dirty = false;
        for index in 0..self.bots.len() {
            let thread_ids: Vec<String> = tasks_of(&self.bots[index])
                .iter()
                .filter_map(Value::as_object)
                .filter_map(|t| get_str(t, "threadId").map(str::to_owned))
                .collect();
            for thread_id in thread_ids {
                let (latest, latest_order) = self.newest_ats(&thread_id)?;
                let Some(task) = task_of_mut(&mut self.bots[index], &thread_id) else {
                    continue;
                };
                let updated_at = get_i64(task, "updatedAt");
                let created_at = get_i64(task, "createdAt").unwrap_or(0);
                let next = match latest {
                    Some(from_messages) if updated_at.is_none_or(|at| from_messages > at) => {
                        from_messages
                    }
                    _ => updated_at.unwrap_or(created_at),
                };
                let order = get_i64(task, "lastThreadOrderAt");
                let order_at = latest_order
                    .map(|from_order| order.unwrap_or(created_at).max(from_order))
                    .or(order);
                if updated_at != Some(next) || order != order_at {
                    dirty = true;
                }
                task.insert("updatedAt".into(), json!(next));
                task.insert(
                    "lastThreadOrderAt".into(),
                    order_at.map_or_else(undefined, |at| json!(at)),
                );
            }
        }
        Ok(dirty)
    }

    /// `latestMessageAts` for one thread: its newest row's time, and its newest ordering row's.
    fn newest_ats(&self, thread_id: &str) -> Res<(Option<i64>, Option<i64>)> {
        let conn = self.db.connection();
        let latest: Option<i64> = conn
            .query_row(
                "SELECT MAX(at) FROM messages WHERE thread_id = ?1",
                [thread_id],
                |r| r.get(0),
            )
            .map_err(fail)?;
        let order: Option<i64> = conn
            .query_row(
                "SELECT MAX(COALESCE(json_extract(json, '$.turnCompletedAt'), at)) FROM messages WHERE thread_id = ?1 \
                 AND ((role = 'user' AND json_extract(json, '$.peerAsk') IS NULL) OR (role = 'bot' AND kind = 'text' \
                 AND (json_extract(json, '$.turnTerminal') = 1 OR json_extract(json, '$.turnId') IS NULL)))",
                [thread_id],
                |r| r.get(0),
            )
            .map_err(fail)?;
        Ok((latest, order))
    }

    fn first_user_line(&mut self, thread_id: &str) -> Res<Option<String>> {
        Ok(self
            .messages_for(thread_id)?
            .iter()
            .find(|m| {
                get_str(m, "role") == Some("user")
                    && get_str(m, "kind") == Some("text")
                    && get_str(m, "text").is_some_and(|t| !trim(t).is_empty())
            })
            .and_then(|m| get_str(m, "text"))
            .map(words::title_from_message))
    }

    // ---- saving -------------------------------------------------------------------------------

    /// `saveBots`: the whole list, synced, before it returns.
    pub fn save_bots(&self) -> Res<()> {
        self.save_bots_slice(&self.bots)
    }

    /// Saves an arbitrary candidate bot list to `bots.json` atomically (`0o600`).
    fn save_bots_slice(&self, bots: &[Obj]) -> Res<()> {
        let saved: Vec<Value> = bots.iter().map(persisted_bot).collect();
        write_atomic(
            &self.data_dir.join("bots.json"),
            &stringify_raw(&Value::Array(saved)),
        )
        .map_err(|e| format!("bots.json could not be saved: {e}"))
    }

    /// Mirrors `this.saveGroups([], false)` (`server/store.ts:689, 746`) on a roomless personal
    /// place so `groups.json` matches the original's disk footprint.
    fn save_empty_groups(&self) -> Res<()> {
        write_atomic(&self.data_dir.join("groups.json"), "[]")
            .map_err(|e| format!("groups.json could not be saved: {e}"))
    }

    /// `store.sections` (`server/store.ts:654`).
    pub fn sections(&self) -> Vec<String> {
        crate::section_context::read_sections(&self.data_dir)
    }

    /// `store.onChange({ type: "sections" })` (`server/index.ts:4454-4456`).
    pub fn emit_sections(&self) {
        self.broadcast(json!({ "kind": "sections", "sections": self.sections() }));
    }

    fn remember_sections_initial(&mut self) {
        let names: Vec<Option<String>> = self
            .bots
            .iter()
            .map(|bot| get_str(bot, "section").map(str::to_owned))
            .collect();
        let refs: Vec<Option<&str>> = names.iter().map(|s| s.as_deref()).collect();
        match crate::section_context::ensure_sections(&self.data_dir, &refs) {
            Ok(added) => {
                if !added.is_empty() {
                    self.emit_sections();
                }
            }
            Err(error) => {
                eprintln!(
                    "[teams] Startup could not register team names; saved teams and shared instructions were left unchanged: {error}"
                );
            }
        }
    }

    /// `rememberSections(names)` (`server/store.ts:656-664`) + `grantNewDepartments`
    /// (`server/department-grants.ts:27-58`).
    fn remember_sections(
        &mut self,
        names: &[Option<&str>],
    ) -> Result<(), crate::section_context::SectionContextError> {
        let before = self.sections();
        let added = crate::section_context::ensure_sections(&self.data_dir, names)?;
        if !added.is_empty() {
            self.emit_sections();
            self.grant_new_departments(&before, &added);
        }
        Ok(())
    }

    fn grant_new_departments(&mut self, before: &[String], added: &[String]) {
        const MAX_MANAGED: usize = 100;
        let qualifying: Vec<String> = self
            .bots
            .iter()
            .filter(|bot| crate::roster::in_charge_of_every(bot, before))
            .filter_map(|bot| get_str(bot, "id").map(str::to_owned))
            .collect();
        for id in qualifying {
            let Some(chief) = self.bot(&id).cloned() else {
                continue;
            };
            let current_sections = self.sections();
            let live: Vec<String> = added
                .iter()
                .filter(|name| current_sections.contains(name))
                .cloned()
                .collect();
            let others: Vec<String> = before
                .iter()
                .filter(|name| current_sections.contains(name))
                .cloned()
                .collect();
            if live.is_empty() || !crate::roster::in_charge_of_every(&chief, &others) {
                continue;
            }
            let previous: Vec<String> = chief
                .get("managedSections")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let mut merged = previous.clone();
            for name in &live {
                if !merged.contains(name) {
                    merged.push(name.clone());
                }
            }
            if merged.len() == previous.len() || merged.len() > MAX_MANAGED {
                continue;
            }
            let patch = obj(json!({ "managedSections": merged }));
            if let Err(error) = self.patch_bot(&id, &patch) {
                let name = get_str(&chief, "name").unwrap_or(&id);
                eprintln!("[teams] Could not add the new department to {name}: {error}");
            }
        }
    }

    fn bot_is_busy(bot: &Obj) -> bool {
        truthy(get(bot, "busy"))
            || tasks_of(bot)
                .iter()
                .filter_map(Value::as_object)
                .any(|task| truthy(get(task, "busy")))
    }

    /// `renameSection(name, nextName)` (`server/store.ts:666-705`).
    pub fn rename_section(
        &mut self,
        name: &str,
        next_name: &str,
    ) -> Result<Option<&'static str>, crate::section_context::SectionContextError> {
        let sections = self.sections();
        if name.is_empty() || !sections.iter().any(|s| s == name) {
            return Ok(Some("No such department"));
        }
        let next_name = trim(next_name);
        if next_name.is_empty()
            || crate::js::utf16_len(next_name) > 60
            || next_name
                .chars()
                .any(|c| (c as u32) < 32 || (c as u32) == 127)
        {
            return Ok(Some(
                "Department name must be 1 to 60 characters without control characters",
            ));
        }
        if name == next_name {
            return Ok(None);
        }
        if sections.iter().any(|s| s == next_name) {
            return Ok(Some("A department with that name already exists"));
        }
        let member_ids: HashSet<String> = self
            .bots
            .iter()
            .filter(|bot| {
                crate::section_context::section_context_key(get_str(bot, "section")) == name
            })
            .filter_map(|bot| get_str(bot, "id").map(str::to_owned))
            .collect();
        let affected_ids: Vec<String> = self
            .bots
            .iter()
            .filter(|bot| {
                let id = get_str(bot, "id").unwrap_or("");
                member_ids.contains(id)
                    || bot
                        .get("managedSections")
                        .and_then(Value::as_array)
                        .is_some_and(|list| {
                            list.iter().filter_map(Value::as_str).any(|s| {
                                crate::section_context::section_context_key(Some(s)) == name
                            })
                        })
            })
            .filter_map(|bot| get_str(bot, "id").map(str::to_owned))
            .collect();
        if affected_ids
            .iter()
            .filter_map(|id| self.bot(id))
            .any(Self::bot_is_busy)
        {
            return Ok(Some(
                "Stop this department's active work before renaming it",
            ));
        }
        if member_ids.is_empty() {
            return self.change_empty_section(name, Some(next_name));
        }
        let next_bots: Vec<Obj> = self
            .bots
            .iter()
            .map(|bot| {
                let mut next = bot.clone();
                let id = get_str(bot, "id").unwrap_or("");
                if member_ids.contains(id) {
                    next.insert("section".into(), Value::String(next_name.to_owned()));
                }
                if let Some(Value::Array(list)) = bot.get("managedSections") {
                    let mut deduped = Vec::new();
                    let mut seen = HashSet::new();
                    for item in list {
                        let mapped = match item.as_str() {
                            Some(s)
                                if crate::section_context::section_context_key(Some(s)) == name =>
                            {
                                next_name.to_owned()
                            }
                            Some(s) => s.to_owned(),
                            None => continue,
                        };
                        if seen.insert(mapped.clone()) {
                            deduped.push(Value::String(mapped));
                        }
                    }
                    next.insert("managedSections".into(), Value::Array(deduped));
                }
                next
            })
            .collect();
        if let Err(err) = self.save_bots_slice(&next_bots) {
            return Err(crate::section_context::SectionContextError::Io(err));
        }
        if let Err(err) = self.save_empty_groups() {
            let _ = self.save_bots_slice(&self.bots);
            return Err(crate::section_context::SectionContextError::Io(err));
        }
        if let Err(err) =
            crate::section_context::change_empty_section(&self.data_dir, name, Some(next_name))
        {
            let _ = self.save_bots_slice(&self.bots);
            return Err(err);
        }
        self.bots = next_bots;
        for id in &affected_ids {
            let _ = self.emit_bot(id, None);
        }
        self.emit_sections();
        Ok(None)
    }

    /// `changeEmptySection(name, nextName)` (`server/store.ts:707-727`).
    pub fn change_empty_section(
        &mut self,
        name: &str,
        next_name: Option<&str>,
    ) -> Result<Option<&'static str>, crate::section_context::SectionContextError> {
        let sections = self.sections();
        if !sections.iter().any(|s| s == name) {
            return Ok(Some("No such department"));
        }
        if self
            .bots
            .iter()
            .any(|bot| crate::section_context::section_context_key(get_str(bot, "section")) == name)
        {
            return Ok(Some(
                "Move all bots (including archived bots) and group chats out of this department first",
            ));
        }
        if let Some(next) = next_name
            && next != name
            && sections.iter().any(|s| s == next)
        {
            return Ok(Some("A department with that name already exists"));
        }
        if next_name == Some(name) {
            return Ok(None);
        }
        let mut grants: HashMap<String, Vec<Value>> = HashMap::new();
        let mut revoked_ids = Vec::new();
        for bot in &self.bots {
            let Some(Value::Array(list)) = bot.get("managedSections") else {
                continue;
            };
            let has_name = list
                .iter()
                .filter_map(Value::as_str)
                .any(|s| crate::section_context::section_context_key(Some(s)) == name);
            if !has_name {
                continue;
            }
            let filtered: Vec<Value> = list
                .iter()
                .filter(|item| {
                    item.as_str().is_none_or(|s| {
                        crate::section_context::section_context_key(Some(s)) != name
                    })
                })
                .cloned()
                .collect();
            if let Some(id) = get_str(bot, "id") {
                grants.insert(id.to_owned(), filtered);
                revoked_ids.push(id.to_owned());
            }
        }
        if !revoked_ids.is_empty() {
            let next_bots: Vec<Obj> = self
                .bots
                .iter()
                .map(|bot| {
                    let mut next = bot.clone();
                    if let Some(id) = get_str(bot, "id")
                        && let Some(filtered) = grants.get(id)
                    {
                        next.insert("managedSections".into(), Value::Array(filtered.clone()));
                    }
                    next
                })
                .collect();
            self.save_bots_slice(&next_bots)
                .map_err(crate::section_context::SectionContextError::Io)?;
            self.bots = next_bots;
            for id in &revoked_ids {
                let _ = self.emit_bot(id, None);
            }
        }
        crate::section_context::change_empty_section(&self.data_dir, name, next_name)?;
        self.emit_sections();
        Ok(None)
    }

    /// `deleteSection(name)` (`server/store.ts:729-759`).
    pub fn delete_section(
        &mut self,
        name: &str,
    ) -> Result<Option<&'static str>, crate::section_context::SectionContextError> {
        let sections = self.sections();
        if name.is_empty() || !sections.iter().any(|s| s == name) {
            return Ok(Some("No such department"));
        }
        if self
            .bots
            .iter()
            .filter(|bot| {
                crate::section_context::section_context_key(get_str(bot, "section")) == name
            })
            .any(Self::bot_is_busy)
        {
            return Ok(Some(
                "Stop this department's active work before deleting it",
            ));
        }
        let next_bots: Vec<Obj> = self
            .bots
            .iter()
            .map(|bot| {
                let mut next = bot.clone();
                if crate::section_context::section_context_key(get_str(bot, "section")) == name {
                    let mut patch = Obj::new();
                    patch.insert("section".into(), undefined());
                    let patch = Self::reshow_when_moved(bot, &patch);
                    assign(&mut next, &patch);
                }
                if let Some(Value::Array(list)) = bot.get("managedSections") {
                    let filtered: Vec<Value> = list
                        .iter()
                        .filter(|item| {
                            item.as_str().is_none_or(|s| {
                                crate::section_context::section_context_key(Some(s)) != name
                            })
                        })
                        .cloned()
                        .collect();
                    next.insert("managedSections".into(), Value::Array(filtered));
                }
                next
            })
            .collect();
        if crate::roster::chief_conflict(&next_bots) {
            return Ok(Some(
                "General already has a Chief of Staff. Move or change this department's Chief before deleting it",
            ));
        }
        self.save_bots_slice(&next_bots)
            .map_err(crate::section_context::SectionContextError::Io)?;
        if let Err(err) = self.save_empty_groups() {
            let _ = self.save_bots_slice(&self.bots);
            return Err(crate::section_context::SectionContextError::Io(err));
        }
        if let Err(err) = crate::section_context::change_empty_section(&self.data_dir, name, None) {
            let _ = self.save_bots_slice(&self.bots);
            return Err(err);
        }
        self.bots = next_bots;
        let all_ids: Vec<String> = self
            .bots
            .iter()
            .filter_map(|bot| get_str(bot, "id").map(str::to_owned))
            .collect();
        for id in &all_ids {
            let _ = self.emit_bot(id, None);
        }
        self.emit_sections();
        Ok(None)
    }

    /// `setBotsSection(botIds, section)` (`server/store.ts:1550-1584`).
    pub fn set_bots_section(
        &mut self,
        bot_ids: &[String],
        section: &str,
    ) -> Result<Result<Vec<Obj>, SetBotsSectionRefusal>, crate::section_context::SectionContextError>
    {
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        for id in bot_ids {
            if seen.insert(id.clone()) {
                ids.push(id.clone());
            }
        }
        let mut selected = Vec::with_capacity(ids.len());
        for id in &ids {
            let Some(bot) = self.bot(id) else {
                return Ok(Err(SetBotsSectionRefusal::Unavailable));
            };
            if truthy(get(bot, "hidden")) {
                return Ok(Err(SetBotsSectionRefusal::Unavailable));
            }
            selected.push(bot.clone());
        }
        let target_section = crate::section_context::section_context_key(Some(section));
        let mut patches: HashMap<String, Obj> = HashMap::new();
        for bot in &selected {
            let id = get_str(bot, "id").unwrap_or("").to_owned();
            let mut raw = Obj::new();
            raw.insert(
                "section".into(),
                if target_section.is_empty() {
                    undefined()
                } else {
                    Value::String(target_section.to_owned())
                },
            );
            patches.insert(id, Self::reshow_when_moved(bot, &raw));
        }
        let mut changed_ids = Vec::new();
        let next_bots: Vec<Obj> = self
            .bots
            .iter()
            .map(|bot| {
                let id = get_str(bot, "id").unwrap_or("");
                let Some(patch) = patches.get(id) else {
                    return bot.clone();
                };
                let mut next = bot.clone();
                assign(&mut next, patch);
                if stringify_raw(&clean_bot_value(&next)) != stringify_raw(&clean_bot_value(bot)) {
                    changed_ids.push(id.to_owned());
                }
                next
            })
            .collect();
        if crate::roster::chief_conflict(&next_bots) {
            return Ok(Err(SetBotsSectionRefusal::ChiefConflict));
        }
        if !changed_ids.is_empty() {
            self.save_bots_slice(&next_bots)
                .map_err(crate::section_context::SectionContextError::Io)?;
            self.bots = next_bots;
            for id in &changed_ids {
                let _ = self.emit_bot(id, None);
            }
        }
        self.remember_sections(&[Some(target_section)])?;
        let out: Vec<Obj> = ids.iter().filter_map(|id| self.bot(id).cloned()).collect();
        Ok(Ok(out))
    }

    /// `updateTeamMembers(section, addIds, removeIds)` (`server/store.ts:1586-1607`).
    pub fn update_team_members(
        &mut self,
        section: &str,
        add_ids: &[String],
        remove_ids: &[String],
    ) -> Result<
        Result<Vec<Obj>, UpdateTeamMembersRefusal>,
        crate::section_context::SectionContextError,
    > {
        let key = crate::section_context::section_context_key(Some(section));
        if key.is_empty() || !self.sections().iter().any(|s| s == key) {
            return Ok(Err(UpdateTeamMembersRefusal::Unavailable));
        }
        let adds: HashSet<&str> = add_ids.iter().map(String::as_str).collect();
        let removes: HashSet<&str> = remove_ids.iter().map(String::as_str).collect();
        let mut ids = Vec::new();
        let mut id_set = HashSet::new();
        for id in add_ids.iter().chain(remove_ids.iter()) {
            if id_set.insert(id.clone()) {
                ids.push(id.clone());
            }
        }
        for id in &ids {
            let Some(bot) = self.bot(id) else {
                return Ok(Err(UpdateTeamMembersRefusal::Unavailable));
            };
            if truthy(get(bot, "hidden")) {
                return Ok(Err(UpdateTeamMembersRefusal::Unavailable));
            }
            if adds.contains(id.as_str()) && removes.contains(id.as_str()) {
                return Ok(Err(UpdateTeamMembersRefusal::MembershipChanged));
            }
            if removes.contains(id.as_str())
                && crate::section_context::section_context_key(get_str(bot, "section")) != key
            {
                return Ok(Err(UpdateTeamMembersRefusal::MembershipChanged));
            }
        }
        let next_bots: Vec<Obj> = self
            .bots
            .iter()
            .map(|bot| {
                let id = get_str(bot, "id").unwrap_or("");
                if !id_set.contains(id) {
                    return bot.clone();
                }
                let mut raw = Obj::new();
                raw.insert(
                    "section".into(),
                    if adds.contains(id) {
                        Value::String(key.to_owned())
                    } else {
                        undefined()
                    },
                );
                let patch = Self::reshow_when_moved(bot, &raw);
                let mut next = bot.clone();
                assign(&mut next, &patch);
                next
            })
            .collect();
        if crate::roster::chief_conflict(&next_bots) {
            return Ok(Err(UpdateTeamMembersRefusal::ChiefConflict));
        }
        if !ids.is_empty() {
            self.save_bots_slice(&next_bots)
                .map_err(crate::section_context::SectionContextError::Io)?;
            self.bots = next_bots;
            for id in &ids {
                let _ = self.emit_bot(id, None);
            }
        }
        let out: Vec<Obj> = self
            .bots
            .iter()
            .filter(|bot| get_str(bot, "id").is_some_and(|id| id_set.contains(id)))
            .cloned()
            .collect();
        Ok(Ok(out))
    }

    /// `commitRegistryChange`: the change stays only if its save succeeds.
    fn commit(&mut self, bot_id: &str, change: impl FnOnce(&mut Obj)) -> Res<()> {
        let index = self.bot_index(bot_id).ok_or("no such bot")?;
        let before = self.bots[index].clone();
        change(&mut self.bots[index]);
        if let Err(error) = self.save_bots() {
            self.bots[index] = before;
            return Err(error);
        }
        Ok(())
    }

    fn soul_file(&self, bot_id: &str) -> PathBuf {
        self.data_dir.join("bots").join(bot_id).join("SOUL.md")
    }

    /// `writeSoulMirror`.
    fn write_soul_mirror(&self, bot_id: &str, soul: &str) -> Res<()> {
        let file = self.soul_file(bot_id);
        if let Some(folder) = file.parent() {
            let mut dir_builder = std::fs::DirBuilder::new();
            dir_builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                dir_builder.mode(0o700);
            }
            dir_builder.create(folder).map_err(fail)?;
        }
        write_atomic(&file, soul)
    }

    // ---- announcing ---------------------------------------------------------------------------

    pub fn broadcast(&self, payload: Value) {
        if self.publishing {
            let payload = clean(&payload);
            let member = if payload.get("kind").and_then(Value::as_str) == Some("config") {
                openmausbot_runtime::hub::MemberPayload::Other(
                    crate::app_config::config_for_access(payload.clone(), false),
                )
            } else {
                crate::visibility::member_frame_payload(&payload)
            };
            let mut ctx = crate::visibility::StoreFilterCtx::ReadOnly(&self.bots);
            self.hub.broadcast_with(
                Event {
                    payload,
                    member,
                    person: None,
                    form: None,
                },
                &mut ctx,
            );
        }
    }

    /// `broadcast(payload, { adminOnly: true })` (`server/index.ts:1342, 1350, 4672`).
    pub fn broadcast_admin_only(&self, payload: Value) {
        if self.publishing {
            let payload = clean(&payload);
            let mut ctx = crate::visibility::StoreFilterCtx::ReadOnly(&self.bots);
            self.hub.broadcast_with(
                Event {
                    payload,
                    member: openmausbot_runtime::hub::MemberPayload::Withheld,
                    person: None,
                    form: None,
                },
                &mut ctx,
            );
        }
    }

    fn emit_message(&self, kind: &str, thread_id: &str, message: &Obj) {
        self.broadcast(json!({ "kind": kind, "threadId": thread_id, "message": crate::wire::page_message(message) }));
    }

    /// `store.onChange` for a `bot` change: the bot's frame, with its open thread's page when that changed.
    fn emit_bot(&mut self, bot_id: &str, changed_thread: Option<&str>) -> Res<()> {
        if !self.publishing {
            return Ok(());
        }
        let Some(bot) = self.bot(bot_id).cloned() else {
            return Ok(());
        };
        let open_thread = get_str(&bot, "threadId").unwrap_or("").to_owned();
        let extra = if self.sent_threads.get(bot_id) == Some(&open_thread) {
            Obj::new()
        } else {
            self.sent_threads
                .insert(bot_id.to_owned(), open_thread.clone());
            crate::wire::page_wire(
                &self.message_page(&open_thread, Some(crate::wire::DEFAULT_PAGE))?,
            )
        };
        let fresh_bot = if self.hub.has_filtered_clients() {
            self.public_bot(bot_id)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .map(|obj| (bot_id.to_owned(), obj))
        } else {
            None
        };
        let thread_ids: Vec<&str> = tasks_of(&bot)
            .iter()
            .filter_map(Value::as_object)
            .filter_map(|t| get_str(t, "threadId"))
            .collect();
        let store = &*self;
        let mut ctx = crate::visibility::StoreFilterCtx::WithFreshBot {
            bots: &store.bots,
            fresh_bot,
        };
        self.hub.send_bot_with(
            &thread_ids,
            changed_thread,
            &extra,
            |only| clean_bot_obj(&store.wire_bot(&bot, only)),
            crate::visibility::member_frame_payload,
            &mut ctx,
        );
        Ok(())
    }

    /// `store.tasks(botId).length`.
    pub fn tasks_len(&self, bot_id: &str) -> usize {
        self.bot(bot_id).map_or(0, |bot| tasks_of(bot).len())
    }

    // ---- transcripts --------------------------------------------------------------------------

    /// Reopens `messages.db` if the file was deleted under the open handle and `FILE_RECHECK_MS`
    /// (1,000 ms) has elapsed (`server/message-db.ts:35, 143-158`).
    pub(crate) fn recheck_db(&mut self) -> Res<()> {
        const FILE_RECHECK_MS: std::time::Duration = std::time::Duration::from_millis(1_000);
        if self.db_checked_at.elapsed() < FILE_RECHECK_MS {
            return Ok(());
        }
        let db_path = self.data_dir.join("messages.db");
        if db_path.exists() {
            self.db_checked_at = std::time::Instant::now();
            return Ok(());
        }
        self.db = MessageDb::open(&db_path).map_err(fail)?;
        self.db_checked_at = std::time::Instant::now();
        Ok(())
    }

    /// `Store.thread(threadId)`: the conversation as its rows hold it, read once and kept.
    fn thread(&mut self, thread_id: &str) -> Res<&mut ThreadState> {
        if !self.threads.contains_key(thread_id) {
            self.recheck_db()?;
            let loaded = History::new(&self.db, &self.data_dir)
                .thread(thread_id)
                .map_err(fail)?;
            let state = ThreadState {
                messages: loaded
                    .messages
                    .iter()
                    .map(|message| message.fields().clone())
                    .collect(),
                active_leaf_id: loaded.active_leaf_id,
            };
            self.threads.insert(thread_id.to_owned(), state);
        }
        self.threads
            .get_mut(thread_id)
            .ok_or_else(|| "thread not loaded".to_owned())
    }

    pub fn messages_for(&mut self, thread_id: &str) -> Res<&Vec<Obj>> {
        Ok(&self.thread(thread_id)?.messages)
    }

    /// `readMessage(threadId, messageId)` (`server/message-db.ts:384-387`): reads directly from
    /// SQLite without stripping or loading the full thread cache.
    pub fn read_message(&self, thread_id: &str, message_id: &str) -> Res<Option<Obj>> {
        let Some(message) = self
            .db
            .read_message(thread_id, message_id)
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        Ok(Some(message.fields().clone()))
    }

    /// `threadsReferencing(fragment)` (`server/message-db.ts:686-690`).
    pub fn threads_referencing(&self, fragment: &str) -> Res<Vec<String>> {
        self.db
            .threads_referencing(fragment)
            .map_err(|e| e.to_string())
    }

    pub fn active_leaf(&mut self, thread_id: &str) -> Res<Option<String>> {
        Ok(self.thread(thread_id)?.active_leaf_id.clone())
    }

    /// `setActiveLeaf(threadId, messageId)` (`server/store.ts:1223-1242`): switches the active
    /// branch to the newest descendant leaf of `message_id`, persists it in `thread_state`, and
    /// broadcasts the `thread` event.
    pub fn set_active_leaf(&mut self, thread_id: &str, message_id: &str) -> Res<Option<String>> {
        let cur = {
            let state = self.thread(thread_id)?;
            if !state
                .messages
                .iter()
                .any(|m| get_str(m, "id") == Some(message_id))
            {
                return Ok(None);
            }
            let mut newest_child: HashMap<&str, (&str, f64)> = HashMap::new();
            for message in &state.messages {
                let Some(parent_id) = get_str(message, "parentId") else {
                    continue;
                };
                let Some(id) = get_str(message, "id") else {
                    continue;
                };
                let at = message
                    .get("at")
                    .and_then(Value::as_f64)
                    .unwrap_or(f64::NEG_INFINITY);
                let replace = match newest_child.get(parent_id) {
                    None => true,
                    Some((_, prev_at)) => at >= *prev_at,
                };
                if replace {
                    newest_child.insert(parent_id, (id, at));
                }
            }
            let mut cur = message_id;
            let mut seen = HashSet::new();
            while seen.insert(cur) {
                let Some((child, _)) = newest_child.get(cur) else {
                    break;
                };
                cur = child;
            }
            let leaf = cur.to_owned();
            state.active_leaf_id = Some(leaf.clone());
            leaf
        };
        self.db
            .set_active_leaf(thread_id, Some(&cur))
            .map_err(|e| e.to_string())?;
        self.broadcast(json!({
            "kind": "thread",
            "threadId": thread_id,
            "activeLeafId": cur,
        }));
        Ok(Some(cur))
    }

    /// `messagesTail` (`server/store.ts:1079-1092`): serves from the in-memory thread cache when
    /// loaded, otherwise reads a bounded tail from `messages.db` without populating the cache when
    /// `hasMore` is true.
    pub fn messages_tail(&mut self, thread_id: &str, limit: usize) -> Res<Page> {
        if let Some(state) = self.threads.get(thread_id) {
            let start = state.messages.len().saturating_sub(limit);
            return Ok(Page {
                messages: state.messages[start..].to_vec(),
                has_more: Some(start > 0),
                active_leaf_id: state.active_leaf_id.clone(),
            });
        }
        self.recheck_db()?;
        let page = History::new(&self.db, &self.data_dir)
            .tail(thread_id, limit)
            .map_err(fail)?;
        let messages: Vec<Obj> = page
            .messages
            .iter()
            .map(|message| message.fields().clone())
            .collect();
        if page.has_more {
            return Ok(Page {
                messages,
                has_more: Some(true),
                active_leaf_id: page.active_leaf_id,
            });
        }
        let start = messages.len().saturating_sub(limit);
        let slice = messages[start..].to_vec();
        let active_leaf_id = page.active_leaf_id;
        self.threads.insert(
            thread_id.to_owned(),
            ThreadState {
                messages,
                active_leaf_id: active_leaf_id.clone(),
            },
        );
        Ok(Page {
            messages: slice,
            has_more: Some(start > 0),
            active_leaf_id,
        })
    }

    /// `messagePages().messagePage`.
    pub fn message_page(&mut self, thread_id: &str, limit: Option<usize>) -> Res<Page> {
        match limit {
            None => {
                let state = self.thread(thread_id)?;
                Ok(Page {
                    messages: state.messages.clone(),
                    has_more: None,
                    active_leaf_id: state.active_leaf_id.clone(),
                })
            }
            Some(limit) => self.messages_tail(thread_id, limit),
        }
    }

    /// `activePath`: the open branch, root first.
    pub fn active_path(&mut self, thread_id: &str) -> Res<Vec<Obj>> {
        let state = self.thread(thread_id)?;
        let by_id: HashMap<&str, &Obj> = state
            .messages
            .iter()
            .filter_map(|m| Some((get_str(m, "id")?, m)))
            .collect();
        let mut path = Vec::new();
        let mut current = state
            .active_leaf_id
            .as_deref()
            .and_then(|leaf| by_id.get(leaf).copied());
        while let Some(message) = current {
            path.push(message.clone());
            if path.len() > state.messages.len() {
                break;
            }
            current = get_str(message, "parentId")
                .filter(|parent| !parent.is_empty())
                .and_then(|parent| by_id.get(parent).copied());
        }
        path.reverse();
        Ok(path)
    }

    /// `importTranscript`: writes a linear transcript into an empty conversation without starting
    /// any turn or sending notifications (`server/store.ts:1094-1101`).
    pub fn import_transcript(
        &mut self,
        thread_id: &str,
        messages: &[Obj],
        active_leaf_id: Option<&str>,
    ) -> Res<()> {
        if !self.messages_for(thread_id)?.is_empty() {
            return Err("Cannot import over an existing conversation".to_owned());
        }
        let rows: Vec<Message> = messages.iter().map(stored).collect::<Res<_>>()?;
        self.db
            .import_thread(thread_id, &rows, active_leaf_id)
            .map_err(fail)?;
        self.threads.remove(thread_id);
        let mut newest: Option<i64> = None;
        let mut newest_order: Option<i64> = None;
        for message in messages {
            if let Some(at) = get_i64(message, "at") {
                newest = Some(newest.map_or(at, |m| m.max(at)));
                if moves_thread_to_top(message) {
                    let order_at = get_i64(message, "turnCompletedAt").unwrap_or(at);
                    newest_order = Some(newest_order.map_or(order_at, |m| m.max(order_at)));
                }
            }
        }
        if let Some(at) = newest {
            self.note_thread_activity(
                thread_id,
                at,
                newest_order.is_some(),
                newest_order.unwrap_or(at),
            );
        }
        Ok(())
    }

    /// `appendMessage`: `message` without `id`; its `at` is now unless it brings one.
    pub fn append_message(&mut self, thread_id: &str, message: Obj) -> Res<Obj> {
        let leaf = self.thread(thread_id)?.active_leaf_id.clone();
        let mut full = obj(json!({ "id": new_id(), "at": now_ms(), "parentId": leaf }));
        assign(&mut full, &redact_bot_authored(message));
        self.db
            .append_message(thread_id, &stored(&full)?)
            .map_err(fail)?;
        let state = self.thread(thread_id)?;
        state.messages.push(full.clone());
        state.active_leaf_id = get_str(&full, "id").map(str::to_owned);
        let at = get_i64(&full, "at").unwrap_or(0);
        let order_at = get_i64(&full, "turnCompletedAt").unwrap_or(at);
        self.note_thread_activity(thread_id, at, moves_thread_to_top(&full), order_at);
        self.emit_message("message", thread_id, &full);
        if get_str(&full, "role") == Some("user") && get_str(&full, "kind") == Some("text") {
            self.dismiss_onboarding_card(thread_id)?;
        }
        Ok(full)
    }

    /// `dismissOnboardingCard`: a person's first words here put the opening card away.
    fn dismiss_onboarding_card(&mut self, thread_id: &str) -> Res<()> {
        let card = self.thread(thread_id)?.messages.iter().find_map(|message| {
            let card = get(message, "card")?.as_object()?;
            (get_str(message, "kind") == Some("options")
                && !truthy(get(card, "requestId"))
                && !truthy(get(card, "dismissed")))
            .then(|| {
                (
                    get_str(message, "id").unwrap_or("").to_owned(),
                    card.clone(),
                )
            })
        });
        if let Some((id, mut card)) = card {
            card.insert("dismissed".into(), Value::Bool(true));
            self.patch_message(thread_id, &id, obj(json!({ "card": card })))?;
        }
        Ok(())
    }

    /// `commandReceipt(kind, key)` (`server/commands.ts:31-35`).
    pub fn command_receipt(
        &self,
        kind: &str,
        key: &str,
    ) -> Res<Option<openmausbot_storage::db::StoredCommandReceipt>> {
        self.db.read_command_receipt(kind, key).map_err(fail)
    }

    /// `patchMessage(threadId, messageId, patch, command)` (`server/store.ts:1244-1258`): updates
    /// the message and writes its `command_receipts` row in one SQLite transaction. If the receipt
    /// already exists, returns the stored message without re-applying or re-emitting.
    pub fn patch_message_with_receipt(
        &mut self,
        thread_id: &str,
        message_id: &str,
        patch: Obj,
        kind: &str,
        key: &str,
    ) -> Res<Option<Obj>> {
        let state = self.thread(thread_id)?;
        let Some(index) = state
            .messages
            .iter()
            .position(|m| get_str(m, "id") == Some(message_id))
        else {
            return Ok(None);
        };
        let previous = state.messages[index].clone();
        let mut next = previous.clone();
        assign(&mut next, &patch);
        let card = get(&patch, "card")
            .or_else(|| get(&previous, "card"))
            .cloned()
            .unwrap_or_else(undefined);
        next.insert("card".into(), card);
        let (result_json, replayed) = self
            .db
            .update_message_with_receipt(thread_id, &stored(&next)?, kind, key, now_ms())
            .map_err(fail)?;
        if replayed {
            let committed = serde_json::from_str::<Obj>(&result_json).unwrap_or(next);
            return Ok(Some(committed));
        }
        if !moves_thread_to_top(&previous) && moves_thread_to_top(&next) {
            let at = get_i64(&next, "at").unwrap_or(0);
            self.note_thread_activity(
                thread_id,
                at,
                true,
                get_i64(&next, "turnCompletedAt").unwrap_or(at),
            );
        }
        self.thread(thread_id)?.messages[index] = next.clone();
        self.emit_message("message.patch", thread_id, &next);
        Ok(Some(next))
    }

    /// `patchMessage`: saved before it is shown.
    pub fn patch_message(
        &mut self,
        thread_id: &str,
        message_id: &str,
        patch: Obj,
    ) -> Res<Option<Obj>> {
        let state = self.thread(thread_id)?;
        let Some(index) = state
            .messages
            .iter()
            .position(|m| get_str(m, "id") == Some(message_id))
        else {
            return Ok(None);
        };
        let previous = state.messages[index].clone();
        let mut next = previous.clone();
        assign(&mut next, &patch);
        let card = get(&patch, "card")
            .or_else(|| get(&previous, "card"))
            .cloned()
            .unwrap_or_else(undefined);
        next.insert("card".into(), card);
        self.db
            .update_message(thread_id, &stored(&next)?)
            .map_err(fail)?;
        if !moves_thread_to_top(&previous) && moves_thread_to_top(&next) {
            let at = get_i64(&next, "at").unwrap_or(0);
            self.note_thread_activity(
                thread_id,
                at,
                true,
                get_i64(&next, "turnCompletedAt").unwrap_or(at),
            );
        }
        self.thread(thread_id)?.messages[index] = next.clone();
        self.emit_message("message.patch", thread_id, &next);
        Ok(Some(next))
    }

    /// `markTerminalAssistantMessage`: the turn's last text line on the open branch is its reply.
    pub fn mark_terminal_assistant_message(
        &mut self,
        thread_id: &str,
        turn_id: &str,
    ) -> Res<Option<Obj>> {
        for message in self.active_path(thread_id)?.iter().rev() {
            if get_str(message, "role") == Some("bot")
                && get_str(message, "kind") == Some("text")
                && get_str(message, "turnId") == Some(turn_id)
            {
                if get_bool(message, "turnTerminal") {
                    return Ok(Some(message.clone()));
                }
                let id = get_str(message, "id").unwrap_or("").to_owned();
                return self.patch_message(
                    thread_id,
                    &id,
                    obj(json!({ "turnTerminal": true, "turnCompletedAt": now_ms() })),
                );
            }
        }
        Ok(None)
    }

    /// `noteThreadActivity`: in memory only; a message never rewrites `bots.json`.
    fn note_thread_activity(&mut self, thread_id: &str, at: i64, for_order: bool, order_at: i64) {
        for bot in &mut self.bots {
            let Some(task) = task_of_mut(bot, thread_id) else {
                continue;
            };
            task.insert(
                "updatedAt".into(),
                json!(get_i64(task, "updatedAt").unwrap_or(0).max(at)),
            );
            if for_order {
                task.insert(
                    "lastThreadOrderAt".into(),
                    json!(
                        get_i64(task, "lastThreadOrderAt")
                            .unwrap_or(0)
                            .max(order_at)
                    ),
                );
            }
        }
    }

    // ---- bots ---------------------------------------------------------------------------------

    fn bot_index(&self, id: &str) -> Option<usize> {
        self.bots
            .iter()
            .position(|bot| get_str(bot, "id") == Some(id))
    }

    pub fn bot(&self, id: &str) -> Option<&Obj> {
        self.bots.iter().find(|bot| get_str(bot, "id") == Some(id))
    }

    /// Reads the raw stored `visibility` field (presence + JSON type) of one bot without
    /// confusing stored JSON objects with internal missing-slot markers.
    pub fn bot_visibility(&self, id: &str) -> Option<StoredVisibility> {
        self.bot(id).map(StoredVisibility::from_bot)
    }

    pub fn bot_by_thread(&self, thread_id: &str) -> Option<&Obj> {
        self.bots.iter().find(|bot| {
            get_str(bot, "threadId") == Some(thread_id) || task_of(bot, thread_id).is_some()
        })
    }

    pub fn task_by_thread(&self, bot_id: &str, thread_id: &str) -> Option<&Obj> {
        task_of(self.bot(bot_id)?, thread_id)
    }

    fn task_mut(&mut self, bot_id: &str, thread_id: &str) -> Option<&mut Obj> {
        let index = self.bot_index(bot_id)?;
        task_of_mut(&mut self.bots[index], thread_id)
    }

    /// `threadBusy`.
    pub fn thread_busy(&self, bot_id: &str, thread_id: &str) -> bool {
        self.task_by_thread(bot_id, thread_id)
            .is_some_and(|task| get_bool(task, "busy"))
            || self.dispatch_claims.contains(thread_id)
    }

    /// `createBot`. `settle` is the route's `patchBot` on the new record, saved with it.
    pub fn create_bot(
        &mut self,
        profile: &Obj,
        seed_messages: bool,
        settle: Option<Obj>,
    ) -> Res<Obj> {
        self.create_bot_with_ids(profile, None, None, seed_messages, settle)
    }

    /// `createBot` with optional preserved `id` and `thread_id` (`server/store.ts:1271-1334`).
    pub fn create_bot_with_ids(
        &mut self,
        profile: &Obj,
        keep_id: Option<String>,
        keep_thread_id: Option<String>,
        seed_messages: bool,
        settle: Option<Obj>,
    ) -> Res<Obj> {
        self.remember_sections(&[get_str(profile, "section")])
            .map_err(|e| e.to_string())?;
        let name = match get_str(profile, "name")
            .map(trim)
            .filter(|name| !name.is_empty())
        {
            Some(name) => name.to_owned(),
            None => words::pick_bot_name(self.bots.iter().filter_map(|bot| get_str(bot, "name"))),
        };
        let soul = get_str(profile, "soul").unwrap_or("").to_owned();
        let description = get_str(profile, "description").unwrap_or("").to_owned();
        let section =
            crate::section_context::section_context_key(get_str(profile, "section")).to_owned();
        let id = keep_id.unwrap_or_else(new_id);
        let thread_id = keep_thread_id.unwrap_or_else(new_id);
        let created_at = now_ms();
        let mut bot = obj(json!({
            "id": id, "threadId": thread_id, "name": name,
            "title": get_str(profile, "title").unwrap_or(""), "description": description,
            "soul": soul, "soulHash": soul_hash(&soul), "notifications": true,
            "color": get_str(profile, "color").map_or_else(|| words::rotation_color(self.bots.len()).to_owned(), str::to_owned),
        }));
        bot.insert(
            "mascotFaceColor".into(),
            profile
                .get("mascotFaceColor")
                .cloned()
                .unwrap_or_else(undefined),
        );
        if let Some(expr) = get_str(profile, "mascotExpression").filter(|s| !s.is_empty()) {
            bot.insert("mascotExpression".into(), json!(expr));
        }
        if let Some(body) = get_str(profile, "mascotBody") {
            bot.insert("mascotBody".into(), json!(body));
        }
        if let Some(vis) = profile.get("visibility").filter(|v| !is_undefined(v)) {
            bot.insert("visibility".into(), vis.clone());
        }
        if let Some(tool_scope) = profile.get("toolScope").filter(|v| !is_undefined(v)) {
            bot.insert("toolScope".into(), tool_scope.clone());
        }
        bot.insert("unread".into(), Value::Bool(false));
        bot.insert(
            "modelSelection".into(),
            get(profile, "modelSelection")
                .cloned()
                .unwrap_or_else(|| Value::Object(self.default_selection.clone())),
        );
        bot.insert("resumeCursors".into(), json!({}));
        bot.insert("createdAt".into(), json!(created_at));
        if !section.is_empty() {
            bot.insert("section".into(), json!(section));
        }
        if let Some(cwd) = get_str(profile, "cwd").filter(|s| !s.is_empty()) {
            bot.insert("cwd".into(), json!(cwd));
        }
        let mut task = obj(
            json!({ "threadId": thread_id, "title": words::UNTITLED_THREAD, "createdAt": created_at, "updatedAt": created_at }),
        );
        if seed_messages {
            task.insert("lastThreadOrderAt".into(), json!(created_at));
        }
        assign(
            &mut task,
            &obj(
                json!({ "resumeCursors": {}, "unread": false, "activity": "idle", "busy": false }),
            ),
        );
        bot.insert("tasks".into(), json!([task]));

        // Saved before it is shown or greets, so an interrupted creation leaves no half-made bot.
        // `opts.settle` (`store.patchBot`) emits its own `bot` frame before `createBot` announces the bot
        // (`server/store.ts:1322`), so keep `self.publishing` live during `settle`.
        self.bots.insert(0, bot);
        let settled = match settle {
            Some(patch) => self
                .apply_bot_patch(&id, &patch)
                .and_then(|()| self.save_bots()),
            None => self.save_bots(),
        };
        if let Err(error) = settled {
            self.bots
                .retain(|made| get_str(made, "id") != Some(id.as_str()));
            return Err(error);
        }
        if let Err(error) = self.write_soul_mirror(&id, &soul) {
            eprintln!("[bot-folder] could not write SOUL.md mirror for {id}: {error}");
        }
        self.emit_bot(&id, None)?;
        if seed_messages {
            let mut greeting = words::initial_greeting_message(
                &name,
                &self.language,
                trim(&soul).is_empty() && trim(&description).is_empty(),
                self.person.as_deref(),
            );
            greeting.insert("at".into(), json!(created_at));
            self.append_message(&thread_id, greeting)?;
        }
        self.bot(&id)
            .cloned()
            .ok_or_else(|| "the new bot is gone".to_owned())
    }

    /// The in-memory half of `patchBot`, then its announcement (its save is the caller's).
    fn apply_bot_patch(&mut self, id: &str, patch: &Obj) -> Res<()> {
        let index = self.bot_index(id).ok_or("no such bot")?;
        let bot = &mut self.bots[index];
        assign(bot, patch);
        let open_thread = get_str(bot, "threadId").unwrap_or("").to_owned();
        if let Some(task) = task_of_mut(bot, &open_thread) {
            for key in ["resumeCursors", "rewound", "pinnedMessageId", "unread"] {
                if let Some(value) = patch.get(key) {
                    task.insert(key.into(), value.clone());
                }
            }
            let unread = any_task_unread(bot);
            bot.insert("unread".into(), Value::Bool(unread));
        }
        self.emit_bot(id, None)
    }

    /// `reshowWhenMoved`: a MausBot hidden from the sidebar comes back when it is renamed or moved
    /// to another department, unless the same change says whether to show it.
    fn reshow_when_moved(bot: &Obj, patch: &Obj) -> Obj {
        let mut patch = patch.clone();
        let renamed = get_str(&patch, "name")
            .is_some_and(|name| trim(name) != trim(get_str(bot, "name").unwrap_or("")));
        let moved = patch.contains_key("section")
            && crate::section_context::section_context_key(get_str(&patch, "section"))
                != crate::section_context::section_context_key(get_str(bot, "section"));
        if truthy(get(bot, "defaultBot"))
            && truthy(get(bot, "sidebarHidden"))
            && !patch.contains_key("sidebarHidden")
            && (renamed || moved)
        {
            patch.insert("sidebarHidden".into(), Value::Bool(false));
        }
        patch
    }

    /// `patchBotProfile`: the profile fields saved in one write; new standing instructions bring their
    /// hash, clear the drift mark and are mirrored to `SOUL.md`.
    pub fn patch_bot_profile(&mut self, id: &str, patch: &Obj) -> Res<()> {
        let index = self.bot_index(id).ok_or("no such bot")?;
        let before = self.bots[index].clone();
        let patch = Self::reshow_when_moved(&before, patch);
        let soul = get_str(&patch, "soul").map(str::to_owned);
        let bot = &mut self.bots[index];
        assign(bot, &patch);
        if let Some(soul) = &soul {
            bot.insert("soulHash".into(), json!(soul_hash(soul)));
            bot.insert("soulDrift".into(), Value::Bool(false));
        }
        if let Err(error) = self.save_bots() {
            self.bots[index] = before;
            return Err(error);
        }
        if let Some(soul) = &soul
            && let Err(error) = self.write_soul_mirror(id, soul)
        {
            eprintln!("[bot-folder] could not write SOUL.md mirror for {id}: {error}");
        }
        self.emit_bot(id, None)
    }

    /// `patchBot` for plain fields (no tool scope, connector or model change).
    pub fn patch_bot(&mut self, id: &str, patch: &Obj) -> Res<()> {
        let index = self.bot_index(id).ok_or("no such bot")?;
        let before = self.bots[index].clone();
        let patch = &Self::reshow_when_moved(&before, patch);
        let publishing = std::mem::replace(&mut self.publishing, false);
        let applied = self
            .apply_bot_patch(id, patch)
            .and_then(|()| self.save_bots());
        self.publishing = publishing;
        if let Err(error) = applied {
            self.bots[index] = before;
            return Err(error);
        }
        self.emit_bot(id, None)
    }

    /// `setSoul(id, soul)` (`server/store.ts:1546-1548`).
    pub fn set_soul(&mut self, id: &str, soul: &str) -> Res<Option<Obj>> {
        if self.bot(id).is_none() {
            return Ok(None);
        }
        self.patch_bot_profile(id, &obj(json!({ "soul": soul })))?;
        Ok(self.bot(id).cloned())
    }

    /// `setChiefOfStaff(id, section)` (`server/store.ts:1648-1668`).
    pub fn set_chief_of_staff_scoped(
        &mut self,
        id: Option<&str>,
        section: Option<&str>,
    ) -> Res<Option<Vec<Obj>>> {
        let scope = match id {
            Some(target_id) => {
                let Some(selected) = self.bot(target_id) else {
                    return Ok(None);
                };
                crate::roster::chief_scope(selected)
            }
            None => {
                let mut probe = Obj::new();
                if let Some(sec) = section {
                    probe.insert("section".into(), json!(sec));
                }
                crate::roster::chief_scope(&probe)
            }
        };
        let mut changed_ids = Vec::new();
        for bot in &mut self.bots {
            if crate::roster::chief_scope(bot) != scope {
                continue;
            }
            let bot_id = get_str(bot, "id").unwrap_or("").to_owned();
            let next = id == Some(bot_id.as_str());
            if truthy(get(bot, "chiefOfStaff")) == next && !(next && truthy(get(bot, "hidden"))) {
                continue;
            }
            bot.insert("chiefOfStaff".into(), Value::Bool(next));
            if next {
                bot.insert("hidden".into(), Value::Bool(false));
            } else {
                delete(bot, "managedSections");
            }
            changed_ids.push(bot_id);
        }
        if !changed_ids.is_empty() {
            self.save_bots()?;
        }
        for bot_id in &changed_ids {
            self.emit_bot(bot_id, None)?;
        }
        let changed = changed_ids
            .iter()
            .filter_map(|bot_id| self.bot(bot_id).cloned())
            .collect();
        Ok(Some(changed))
    }

    fn set_chief_of_staff(&mut self, id: &str) -> Res<()> {
        let _ = self.set_chief_of_staff_scoped(Some(id), None)?;
        Ok(())
    }

    /// `reorderBots(botIds)` (`server/store.ts:1950-1955`, `shared/bot-order.ts`).
    pub fn reorder_bots(&mut self, bot_ids: &[String]) -> Res<Option<Vec<Obj>>> {
        if bot_ids.is_empty() {
            return Ok(None);
        }
        let mut rank: HashMap<&str, usize> = HashMap::with_capacity(bot_ids.len());
        for (index, id) in bot_ids.iter().enumerate() {
            if rank.insert(id.as_str(), index).is_some() {
                return Ok(None);
            }
        }
        let known: HashSet<&str> = self
            .bots
            .iter()
            .filter_map(|bot| get_str(bot, "id"))
            .collect();
        if bot_ids.iter().any(|id| !known.contains(id.as_str())) {
            return Ok(None);
        }
        let mut slots = Vec::with_capacity(bot_ids.len());
        for (index, bot) in self.bots.iter().enumerate() {
            if let Some(id) = get_str(bot, "id")
                && rank.contains_key(id)
            {
                slots.push(index);
            }
        }
        let mut moved: Vec<Obj> = slots.iter().map(|&slot| self.bots[slot].clone()).collect();
        moved.sort_by_key(|bot| {
            rank.get(get_str(bot, "id").unwrap_or(""))
                .copied()
                .unwrap_or(usize::MAX)
        });
        let mut next = self.bots.clone();
        for (slot, bot) in slots.into_iter().zip(moved) {
            next[slot] = bot;
        }
        self.save_bots_slice(&next)?;
        self.bots = next;
        let all_ids: Vec<Value> = self
            .bots
            .iter()
            .filter_map(|bot| get_str(bot, "id").map(|id| json!(id)))
            .collect();
        self.broadcast(json!({ "kind": "bots.order", "botIds": all_ids }));
        Ok(Some(self.bots.clone()))
    }

    /// `project(botId, projectId)` (`server/store.ts:1908-1910`).
    pub fn project(&self, bot_id: &str, project_id: &str) -> Option<&Obj> {
        self.bot(bot_id)?
            .get("projects")?
            .as_array()?
            .iter()
            .filter_map(Value::as_object)
            .find(|p| get_str(p, "id") == Some(project_id))
    }

    /// `createProject(botId, name, emoji)` (`server/store.ts:1912-1923`).
    pub fn create_project(
        &mut self,
        bot_id: &str,
        name: &str,
        emoji: Option<&str>,
    ) -> Res<Option<Obj>> {
        let trimmed = crate::js::trim(name);
        if self.bot(bot_id).is_none()
            || trimmed.is_empty()
            || emoji.is_some_and(|e| !is_project_emoji(e))
        {
            return Ok(None);
        }
        let clipped = crate::js::slice_utf16(trimmed, 0, 80);
        let mut project = Obj::new();
        project.insert("id".into(), json!(new_id()));
        project.insert("name".into(), json!(clipped));
        if let Some(emoji) = emoji {
            project.insert("emoji".into(), json!(emoji));
        }
        let saved = project.clone();
        self.commit(bot_id, move |bot| {
            let mut list = bot
                .get("projects")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            list.push(Value::Object(project));
            bot.insert("projects".into(), Value::Array(list));
        })?;
        self.emit_bot(bot_id, None)?;
        Ok(Some(saved))
    }

    /// `patchProject(botId, projectId, patch)` (`server/store.ts:1925-1934`).
    pub fn patch_project(
        &mut self,
        bot_id: &str,
        project_id: &str,
        name: Option<&str>,
        emoji: Option<Option<&str>>,
    ) -> Res<Option<Obj>> {
        if self.project(bot_id, project_id).is_none() {
            return Ok(None);
        }
        let next_name = match name {
            Some(raw) => {
                let trimmed = crate::js::trim(raw);
                if trimmed.is_empty() {
                    return Ok(None);
                }
                Some(crate::js::slice_utf16(trimmed, 0, 80))
            }
            None => None,
        };
        if let Some(Some(e)) = emoji
            && !is_project_emoji(e)
        {
            return Ok(None);
        }
        let pid = project_id.to_owned();
        let emoji_owned = emoji.map(|opt| opt.map(str::to_owned));
        self.commit(bot_id, move |bot| {
            if let Some(list) = bot.get_mut("projects").and_then(Value::as_array_mut)
                && let Some(project) = list
                    .iter_mut()
                    .filter_map(Value::as_object_mut)
                    .find(|p| get_str(p, "id") == Some(pid.as_str()))
            {
                if let Some(n) = next_name {
                    project.insert("name".into(), json!(n));
                }
                match emoji_owned {
                    Some(None) => {
                        project.remove("emoji");
                    }
                    Some(Some(e)) => {
                        project.insert("emoji".into(), json!(e));
                    }
                    None => {}
                }
            }
        })?;
        self.emit_bot(bot_id, None)?;
        Ok(self.project(bot_id, project_id).cloned())
    }

    /// `reorderProjects(botId, projectIds)` (`server/store.ts:1936-1946`).
    pub fn reorder_projects(
        &mut self,
        bot_id: &str,
        project_ids: &[String],
    ) -> Res<Option<Vec<Value>>> {
        let Some(bot) = self.bot(bot_id) else {
            return Ok(None);
        };
        let projects: Vec<Value> = bot
            .get("projects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if project_ids.len() != projects.len() {
            return Ok(None);
        }
        let mut by_id: HashMap<String, Value> = HashMap::with_capacity(projects.len());
        for p in &projects {
            if let Some(id) = p.get("id").and_then(Value::as_str) {
                by_id.insert(id.to_owned(), p.clone());
            }
        }
        if by_id.len() != projects.len() {
            return Ok(None);
        }
        let mut seen = HashSet::with_capacity(project_ids.len());
        let mut reordered = Vec::with_capacity(project_ids.len());
        for id in project_ids {
            if !seen.insert(id.as_str()) {
                return Ok(None);
            }
            let Some(item) = by_id.get(id) else {
                return Ok(None);
            };
            reordered.push(item.clone());
        }
        let saved = reordered.clone();
        self.commit(bot_id, move |bot| {
            bot.insert("projects".into(), Value::Array(reordered));
        })?;
        self.emit_bot(bot_id, None)?;
        Ok(Some(saved))
    }

    /// `deleteProject(botId, projectId)` (`server/store.ts:1962-1972`).
    pub fn delete_project(&mut self, bot_id: &str, project_id: &str) -> Res<bool> {
        if self.project(bot_id, project_id).is_none() {
            return Ok(false);
        }
        let pid = project_id.to_owned();
        self.commit(bot_id, move |bot| {
            if let Some(list) = bot.get_mut("projects").and_then(Value::as_array_mut) {
                list.retain(|p| p.get("id").and_then(Value::as_str) != Some(pid.as_str()));
            }
            if let Some(tasks) = bot.get_mut("tasks").and_then(Value::as_array_mut) {
                for task in tasks.iter_mut().filter_map(Value::as_object_mut) {
                    if get_str(task, "projectId") == Some(pid.as_str()) {
                        task.remove("projectId");
                    }
                }
            }
        })?;
        self.emit_bot(bot_id, None)?;
        Ok(true)
    }

    /// `projectBotForTask(botId, threadId)` (`server/store.ts:1997-2014`).
    pub fn project_bot_for_task(&self, bot_id: &str, thread_id: &str) -> Option<Obj> {
        let bot = self.bot(bot_id)?;
        let task = task_of(bot, thread_id)?;
        Some(crate::wire::project_bot_for_task(bot, task))
    }

    /// `readCursor(threadId)` (`server/index.ts:4043-4046`).
    pub fn read_cursor(&mut self, thread_id: &str) -> Res<Option<String>> {
        let path = self.active_path(thread_id)?;
        Ok(path
            .last()
            .and_then(|msg| get_str(msg, "id").map(str::to_owned)))
    }

    /// `clearAutoSurfacePins(botId, destination)` (`server/store.ts:2046-2058`).
    pub fn clear_auto_surface_pins(&mut self, bot_id: &str, destination: &str) -> Res<usize> {
        let count = self
            .bot(bot_id)
            .map(|bot| {
                tasks_of(bot)
                    .iter()
                    .filter_map(Value::as_object)
                    .filter(|task| {
                        get(task, "surface").is_some()
                            && get_str(task, "surfaceSource") == Some("auto")
                            && get_str(task, "surface") != Some(destination)
                    })
                    .count()
            })
            .unwrap_or(0);
        if count == 0 {
            return Ok(0);
        }
        let dest = destination.to_owned();
        self.commit(bot_id, |bot| {
            if let Some(Value::Array(tasks)) = bot.get_mut("tasks") {
                for task in tasks.iter_mut().filter_map(Value::as_object_mut) {
                    if get(task, "surface").is_some()
                        && get_str(task, "surfaceSource") == Some("auto")
                        && get_str(task, "surface") != Some(dest.as_str())
                    {
                        task.insert("surface".into(), undefined());
                        task.insert("surfaceSource".into(), undefined());
                    }
                }
            }
        })?;
        self.emit_bot(bot_id, None)?;
        Ok(count)
    }

    /// `setAllThreadApprovalMode(botId, mode)` (`server/store.ts:2101-2112`).
    pub fn set_all_thread_approval_mode(&mut self, bot_id: &str, mode: &str) -> Res<Option<Obj>> {
        if self.bot(bot_id).is_none() {
            return Ok(None);
        }
        let mode_owned = mode.to_owned();
        self.commit(bot_id, |bot| {
            let auto_approve = mode_owned == "auto";
            if let Some(Value::Array(tasks)) = bot.get_mut("tasks") {
                for task in tasks.iter_mut().filter_map(Value::as_object_mut) {
                    task.insert("approvalMode".into(), json!(mode_owned));
                    task.insert("autoApprove".into(), Value::Bool(auto_approve));
                }
            }
            bot.insert("approvalMode".into(), json!(mode_owned));
            bot.insert("autoApprove".into(), Value::Bool(auto_approve));
            bot.insert("approvalGrant".into(), undefined());
        })?;
        self.emit_bot(bot_id, None)?;
        Ok(self.bot(bot_id).cloned())
    }

    /// `dropRemovedGrants` + `rewriteGrants` (`server/always-allow.ts:24-53`, `server/store.ts:2115-2120`).
    pub fn drop_removed_grants(&mut self, bot_id: &str, next: &[String]) -> Res<bool> {
        let Some(index) = self.bot_index(bot_id) else {
            return Ok(false);
        };
        let next_set: HashSet<&str> = next.iter().map(String::as_str).collect();
        let removed: HashSet<String> = self.bots[index]
            .get("alwaysAllow")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|key| !next_set.contains(*key))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if removed.is_empty() {
            return Ok(false);
        }
        let mut changed = false;
        let filter_list = |holder: &mut Obj, changed: &mut bool| {
            let Some(items) = holder.get("alwaysAllow").and_then(Value::as_array) else {
                return;
            };
            let has_removed = items
                .iter()
                .filter_map(Value::as_str)
                .any(|k| removed.contains(k));
            if !has_removed {
                return;
            }
            let kept: Vec<Value> = items
                .iter()
                .filter(|v| v.as_str().is_none_or(|k| !removed.contains(k)))
                .cloned()
                .collect();
            holder.insert("alwaysAllow".into(), Value::Array(kept));
            *changed = true;
        };
        filter_list(&mut self.bots[index], &mut changed);
        if let Some(Value::Array(tasks)) = self.bots[index].get_mut("tasks") {
            for task in tasks.iter_mut().filter_map(Value::as_object_mut) {
                filter_list(task, &mut changed);
            }
        }
        if !changed {
            return Ok(false);
        }
        // Removal stays in force in memory even if save fails (`removal = true`).
        self.save_bots()?;
        self.emit_bot(bot_id, None)?;
        Ok(true)
    }

    /// `refreshTaskPermissions(botId, threadId)` (`server/store.ts:2123-2133`).
    pub fn refresh_task_permissions(&mut self, bot_id: &str, thread_id: &str) -> Res<Option<Obj>> {
        let Some(bot) = self.bot(bot_id).cloned() else {
            return Ok(None);
        };
        let Some(task) = task_of(&bot, thread_id).cloned() else {
            return Ok(None);
        };
        let mut without_grant = bot.clone();
        without_grant.insert("approvalGrant".into(), undefined());
        let mode = crate::wire::approval_mode_for(&without_grant);
        let always_allow = get(&bot, "alwaysAllow")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let auto_approve = mode == json!("auto");
        let task_allow = get(&task, "alwaysAllow")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let same_allow = stringify_raw(&task_allow) == stringify_raw(&always_allow);
        if get(&task, "approvalMode") == Some(&mode)
            && get(&task, "autoApprove") == Some(&Value::Bool(auto_approve))
            && same_allow
        {
            return Ok(Some(task));
        }
        self.patch_task(
            bot_id,
            thread_id,
            &obj(json!({
                "approvalMode": mode,
                "autoApprove": auto_approve,
                "alwaysAllow": always_allow,
            })),
        )?;
        Ok(self.task_by_thread(bot_id, thread_id).cloned())
    }

    /// `switchTaskModel` (`server/store.ts:2061-2078`).
    pub fn switch_task_model(
        &mut self,
        bot_id: &str,
        thread_id: &str,
        selection: &Obj,
        update_bot_default: bool,
        reset_approval_to_ask: bool,
        task_patch: &Obj,
    ) -> Res<Option<Obj>> {
        let Some(index) = self.bot_index(bot_id) else {
            return Ok(None);
        };
        if task_of(&self.bots[index], thread_id).is_none() {
            return Ok(None);
        }
        let before = self.bots[index].clone();
        let selection_val = Value::Object(selection.clone());
        let bot_model_val = if update_bot_default {
            selection_val.clone()
        } else {
            before
                .get("modelSelection")
                .cloned()
                .unwrap_or_else(|| Value::Object(Obj::new()))
        };
        let same_sel = |a: &Value, b: &Value| {
            let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else {
                return false;
            };
            get_str(a, "instanceId") == get_str(b, "instanceId")
                && get_str(a, "model") == get_str(b, "model")
                && get_str(a, "effort") == get_str(b, "effort")
                && get_str(a, "variant") == get_str(b, "variant")
        };
        let own_sel = if same_sel(&selection_val, &bot_model_val) {
            undefined()
        } else {
            selection_val.clone()
        };
        let mut next_bot = before.clone();
        if let Some(Value::Array(tasks)) = next_bot.get_mut("tasks") {
            for task in tasks.iter_mut().filter_map(Value::as_object_mut) {
                let tid = get_str(task, "threadId").unwrap_or("").to_owned();
                if tid == thread_id {
                    for key in TASK_PATCH_FIELDS {
                        if let Some(value) = task_patch.get(key) {
                            task.insert(key.to_owned(), value.clone());
                        }
                    }
                    if let Some(title) = get_str(task_patch, "title") {
                        task.insert("title".into(), json!(words::thread_title_from(Some(title))));
                    }
                    if task.contains_key("pinned") && task.get("pinned") != Some(&Value::Bool(true))
                    {
                        delete(task, "pinned");
                    }
                    task.insert("modelSelection".into(), own_sel.clone());
                    if reset_approval_to_ask {
                        task.insert("approvalMode".into(), json!("ask"));
                        task.insert("autoApprove".into(), Value::Bool(false));
                        task.insert("alwaysAllow".into(), json!([]));
                    }
                } else if update_bot_default {
                    let projected = crate::wire::project_bot_for_task(&before, task);
                    let mode = crate::wire::approval_mode_for(&projected);
                    task.insert("approvalMode".into(), mode);
                    let auto_approve = get(task, "autoApprove")
                        .or_else(|| get(&before, "autoApprove"))
                        .cloned()
                        .unwrap_or_else(undefined);
                    task.insert("autoApprove".into(), auto_approve);
                    let always_allow = get(task, "alwaysAllow")
                        .or_else(|| get(&before, "alwaysAllow"))
                        .cloned()
                        .unwrap_or_else(|| json!([]));
                    task.insert("alwaysAllow".into(), always_allow);
                }
            }
        }
        if update_bot_default {
            next_bot.insert("modelSelection".into(), selection_val);
            if reset_approval_to_ask {
                next_bot.insert("approvalMode".into(), json!("ask"));
                next_bot.insert("autoApprove".into(), Value::Bool(false));
                next_bot.insert("alwaysAllow".into(), json!([]));
            }
        }
        self.bots[index] = next_bot;
        if let Err(error) = self.save_bots() {
            self.bots[index] = before;
            return Err(error);
        }
        self.emit_bot(bot_id, None)?;
        Ok(self.task_by_thread(bot_id, thread_id).cloned())
    }

    /// `createDefaultBot`: a new place's MausBot, its Chief of Staff, with its intro as its first message.
    fn create_default_bot(&mut self) -> Res<()> {
        let taken: HashSet<String> = self
            .bots
            .iter()
            .filter_map(|bot| get_str(bot, "name"))
            .map(|name| trim(name).to_lowercase())
            .collect();
        let mut name = words::DEFAULT_BOT_NAME.to_owned();
        let mut n = 2;
        while taken.contains(&name.to_lowercase()) {
            name = format!("{} {n}", words::DEFAULT_BOT_NAME);
            n += 1;
        }
        let created = self.create_bot(
            &obj(json!({ "name": name, "color": words::DEFAULT_BOT_COLOR })),
            false,
            None,
        )?;
        let id = get_str(&created, "id").unwrap_or("").to_owned();
        self.set_chief_of_staff(&id)?;
        self.patch_bot(&id, &obj(json!({ "defaultBot": {} })))?;
        let bot = self.bot(&id).cloned().ok_or("the default bot is gone")?;
        let intro = words::helper_intro_message(
            get_str(&bot, "name").unwrap_or(""),
            truthy(get(&bot, "chiefOfStaff")),
        );
        self.append_message(get_str(&bot, "threadId").unwrap_or(""), intro)?;
        Ok(())
    }

    /// `ensureDefaultBot` for a place: its MausBot is recorded once, and one that is gone is never made again.
    fn ensure_default_bot(&mut self) -> Res<()> {
        let ledger_file = self.data_dir.join("default-bot.json");
        let mut places = std::fs::read_to_string(&ledger_file)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|parsed| parsed.get("places").and_then(Value::as_object).cloned())
            .unwrap_or_default();
        // `server/default-bot.ts:117-125` + `packages/phone-protocol/src/default-bot.ts:29`:
        // `bot.defaultBot && defaultBotPerson(bot) === ""` matches both object `{}` (with absent
        // or blank `person`) and legacy boolean `defaultBot: true`, leaving `marked[0].defaultBot`
        // untouched in `bots.json`.
        let mut marked: Vec<(i64, String)> = self
            .bots
            .iter()
            .filter(|bot| {
                get(bot, "defaultBot").is_some_and(|d| {
                    truthy(Some(d))
                        && d.as_object()
                            .and_then(|o| get_str(o, "person"))
                            .map(trim)
                            .unwrap_or("")
                            .is_empty()
                })
            })
            .map(|bot| {
                (
                    get_i64(bot, "createdAt").unwrap_or(0),
                    get_str(bot, "id").unwrap_or("").to_owned(),
                )
            })
            .collect();
        marked.sort_by_key(|(created_at, _)| *created_at);
        for (_, extra) in marked.iter().skip(1) {
            self.patch_bot(
                extra,
                &obj(json!({ "defaultBot": undefined(), "sidebarHidden": undefined() })),
            )?;
        }
        let Some((_, id)) = marked.first() else {
            // Adopting an older install's unmarked MausBot is not ported; a place without a marked one keeps what it has.
            return Ok(());
        };
        if places.get("").and_then(Value::as_str) != Some(id.as_str()) {
            places.insert(String::new(), json!(id));
            write_atomic(
                &ledger_file,
                &stringify(&json!({ "v": 1, "places": places })),
            )?;
        }
        Ok(())
    }

    // ---- threads ------------------------------------------------------------------------------

    /// `buildTask`: a new thread at its bot's level or an explicit `"ask" | "full"` level.
    #[allow(clippy::too_many_arguments)]
    fn build_task(
        &self,
        bot: &Obj,
        title: Option<&str>,
        project_id: Option<&str>,
        model_selection: Option<&Value>,
        cwd: Option<&Value>,
        opened_by: Option<&Value>,
        approval_mode: Option<&str>,
    ) -> Obj {
        let created_at = now_ms();
        let mut task = obj(
            json!({ "threadId": new_id(), "title": words::thread_title_from(title), "createdAt": created_at, "updatedAt": created_at }),
        );
        if let Some(cwd) = cwd.filter(|cwd| !is_undefined(cwd)) {
            task.insert("cwd".into(), cwd.clone());
        }
        if let Some(pid) = project_id.filter(|pid| !pid.is_empty()) {
            task.insert("projectId".into(), json!(pid));
        }
        if let Some(opened_by) = opened_by {
            task.insert("openedBy".into(), opened_by.clone());
        }
        task.insert("resumeCursors".into(), json!({}));
        if let Some(selection) =
            model_selection.filter(|s| !is_undefined(s) && Some(*s) != bot.get("modelSelection"))
        {
            task.insert("modelSelection".into(), selection.clone());
        }
        if let Some(explicit_mode) = approval_mode {
            task.insert("approvalMode".into(), json!(explicit_mode));
            task.insert("autoApprove".into(), Value::Bool(false));
            task.insert("alwaysAllow".into(), json!([]));
        } else {
            let pending_grant = get(bot, "approvalGrant")
                .and_then(Value::as_object)
                .is_some_and(|grant| !get_bool(grant, "threadOnly"));
            if !pending_grant {
                let mut level_of = bot.clone();
                level_of.insert("approvalGrant".into(), undefined());
                task.insert(
                    "approvalMode".into(),
                    crate::wire::approval_mode_for(&level_of),
                );
                task.insert(
                    "autoApprove".into(),
                    Value::Bool(truthy(get(bot, "autoApprove"))),
                );
                task.insert(
                    "alwaysAllow".into(),
                    get(bot, "alwaysAllow")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                );
            }
        }
        assign(
            &mut task,
            &obj(json!({ "unread": false, "activity": "idle", "busy": false })),
        );
        task
    }

    /// Records who opened `thread_id` in `thread-starters.json` (write-once, never deleted).
    pub fn record_thread_starter(&mut self, thread_id: &str, person: &str) {
        self.thread_starters.set(thread_id, person);
    }

    /// Returns the recorded starter (`personKey`) for `thread_id`, if any.
    pub fn thread_starter(&self, thread_id: &str) -> Option<&str> {
        self.thread_starters.get(thread_id)
    }

    /// `createTask`. `opened_by`: the bot that opens the thread, when no person does.
    pub fn create_task(
        &mut self,
        bot_id: &str,
        title: Option<&str>,
        activate: bool,
        opened_by: Option<&Value>,
    ) -> Res<Option<Obj>> {
        self.create_task_full(bot_id, title, activate, None, opened_by, None, None, None)
    }

    /// `createTask` with all options (`server/store.ts:2142-2154`).
    #[allow(clippy::too_many_arguments)]
    pub fn create_task_full(
        &mut self,
        bot_id: &str,
        title: Option<&str>,
        activate: bool,
        project_id: Option<&str>,
        opened_by: Option<&Value>,
        approval_mode: Option<&str>,
        cwd: Option<&str>,
        starter: Option<&str>,
    ) -> Res<Option<Obj>> {
        let Some(bot) = self.bot(bot_id) else {
            return Ok(None);
        };
        if let Some(pid) = project_id
            && self.project(bot_id, pid).is_none()
        {
            return Ok(None);
        }
        let cwd_val = cwd.map(|c| Value::String(c.to_owned()));
        let task = self.build_task(
            bot,
            title,
            project_id,
            None,
            cwd_val.as_ref(),
            opened_by,
            approval_mode,
        );
        let made = task.clone();
        self.commit(bot_id, |bot| {
            if let Some(Value::Array(tasks)) = bot.get_mut("tasks") {
                tasks.insert(0, Value::Object(made.clone()));
            }
            if activate {
                mirror_active_task(bot, &made);
            }
        })?;
        if let Some(person) = starter
            && let Some(thread_id) = get_str(&task, "threadId")
        {
            self.thread_starters.set(thread_id, person);
        }
        self.emit_bot(bot_id, None)?;
        Ok(Some(task))
    }

    /// `forkTask`: a new thread holding the open branch up to `message_id`.
    pub fn fork_task(
        &mut self,
        bot_id: &str,
        source_thread_id: &str,
        message_id: &str,
    ) -> Res<Option<Obj>> {
        let (Some(bot), Some(source)) = (
            self.bot(bot_id).cloned(),
            self.task_by_thread(bot_id, source_thread_id).cloned(),
        ) else {
            return Ok(None);
        };
        let path = self.active_path(source_thread_id)?;
        let Some(anchor) = path
            .iter()
            .position(|message| get_str(message, "id") == Some(message_id))
        else {
            return Ok(None);
        };
        if get_str(&path[anchor], "kind") != Some("text")
            || !matches!(get_str(&path[anchor], "role"), Some("user" | "bot"))
        {
            return Ok(None);
        }
        let history = &path[..=anchor];
        let title = words::title_from_message(get_str(&path[anchor], "text").unwrap_or(""));
        let mut task = self.build_task(
            &bot,
            Some(&title),
            None,
            source.get("modelSelection"),
            source.get("cwd"),
            None,
            None,
        );
        // A fork starts with the source's effective permissions.
        let source_view = crate::wire::project_bot_for_task(&bot, &source);
        let mode = crate::wire::approval_mode_for(&source_view);
        task.insert("autoApprove".into(), Value::Bool(mode == json!("auto")));
        task.insert("approvalMode".into(), mode);
        task.insert(
            "alwaysAllow".into(),
            get(&source_view, "alwaysAllow")
                .cloned()
                .unwrap_or_else(|| json!([])),
        );
        task.insert(
            "outside".into(),
            source.get("outside").cloned().unwrap_or_else(undefined),
        );
        task.insert(
            "botApi".into(),
            source.get("botApi").cloned().unwrap_or_else(undefined),
        );
        if truthy(get(&source, "botApiAsOwner")) {
            task.insert("botApiAsOwner".into(), Value::Bool(true));
        }
        task.insert(
            "origin".into(),
            json!({ "threadId": source_thread_id, "messageId": message_id }),
        );
        task.insert("lastReadMessageId".into(), json!(message_id));

        let new_thread = get_str(&task, "threadId").unwrap_or("").to_owned();
        let rows: Vec<Message> = history.iter().map(stored).collect::<Res<_>>()?;
        self.db
            .import_thread(&new_thread, &rows, Some(message_id))
            .map_err(fail)?;
        let made = task.clone();
        if let Err(error) = self.commit(bot_id, |bot| {
            if let Some(Value::Array(tasks)) = bot.get_mut("tasks") {
                tasks.insert(0, Value::Object(made));
            }
        }) {
            let _ = self.db.delete_threads(&[new_thread], || Ok(()));
            return Err(error);
        }
        self.emit_bot(bot_id, None)?;
        Ok(Some(task))
    }

    /// `deleteTasks`: transcript rows and `bots.json` commit together; the bot always keeps an open thread.
    pub fn delete_tasks(
        &mut self,
        bot_id: &str,
        thread_ids: &[String],
    ) -> Res<Option<DeletedTasks>> {
        let Some(index) = self.bot_index(bot_id) else {
            return Ok(None);
        };
        let present: HashSet<&str> = tasks_of(&self.bots[index])
            .iter()
            .filter_map(Value::as_object)
            .filter_map(|t| get_str(t, "threadId"))
            .collect();
        let mut unique: Vec<String> = Vec::new();
        for id in thread_ids {
            if !unique.contains(id) {
                unique.push(id.clone());
            }
        }
        let (deleted, missing): (Vec<String>, Vec<String>) = unique
            .into_iter()
            .partition(|id| present.contains(id.as_str()));
        if deleted.is_empty() {
            return Ok(Some(DeletedTasks { deleted, missing }));
        }
        let before = self.bots[index].clone();
        let kept: Vec<Value> = tasks_of(&before)
            .iter()
            .filter(|t| {
                t.as_object()
                    .and_then(|t| get_str(t, "threadId"))
                    .is_none_or(|id| !deleted.iter().any(|d| d == id))
            })
            .cloned()
            .collect();
        let kept_tasks: Vec<&Obj> = kept.iter().filter_map(Value::as_object).collect();
        let (visible, tasks) = match crate::wire::next_open_thread(&kept_tasks, now_ms()) {
            Some(next) => (next.clone(), kept.clone()),
            None => {
                let replacement = self.build_task(&before, None, None, None, None, None, None);
                let mut tasks = vec![Value::Object(replacement.clone())];
                tasks.extend(kept.iter().cloned());
                (replacement, tasks)
            }
        };
        let open_thread = get_str(&before, "threadId").unwrap_or("").to_owned();
        let reopen = deleted.contains(&open_thread)
            || task_of(&before, &open_thread).is_some_and(|task| truthy(get(task, "routineRunId")));
        {
            let bot = &mut self.bots[index];
            bot.insert("tasks".into(), Value::Array(tasks));
            if reopen {
                mirror_active_task(bot, &visible);
            }
            let unread = any_task_unread(bot);
            bot.insert("unread".into(), Value::Bool(unread));
        }
        self.refresh_bot_activity(bot_id);
        let save = self.save_bots();
        let mut refused = None;
        let outcome = self.db.delete_threads(&deleted, || {
            save.map_err(|error| {
                refused = Some(error.clone());
                StorageError::unsupported(error)
            })
        });
        if let Err(error) = outcome {
            self.bots[index] = before;
            return Err(refused.unwrap_or_else(|| error.to_string()));
        }
        for id in &deleted {
            self.forget_thread(id);
        }
        self.emit_bot(bot_id, None)?;
        Ok(Some(DeletedTasks { deleted, missing }))
    }

    /// The rest of `deleteThreadRecord`, once a conversation's rows are gone: what is kept of it in
    /// memory, the files older builds and the engine log left beside it, and `thread.deleted`.
    fn forget_thread(&mut self, thread_id: &str) {
        self.threads.remove(thread_id);
        self.dispatch_claims.remove(thread_id);
        let transcript = self.data_dir.join(format!("messages-{thread_id}.json"));
        let mut imported = transcript.clone().into_os_string();
        imported.push(".imported");
        for file in [
            transcript,
            PathBuf::from(imported),
            self.data_dir
                .join("events")
                .join(format!("{thread_id}.ndjson")),
            self.data_dir
                .join("native")
                .join(format!("{thread_id}.ndjson")),
        ] {
            let _ = std::fs::remove_file(file);
        }
        // `thread.deleted`: the queue of waiting messages is republished (none wait in this build).
        self.broadcast(json!({ "kind": "bot.queued", "queues": {} }));
    }

    /// `deleteBot` for a bot in no room: its record first (a failed save leaves it whole), then each of
    /// its conversations, then what it kept on disk. Its threads' working folders stay, as they do in
    /// the original. `false`: there is no such bot.
    /// `clearVoiceSelections()` (`server/store.ts:1514-1525`).
    pub fn clear_voice_selections(&mut self) -> Res<usize> {
        let mut changed_ids = Vec::new();
        let before = self.bots.clone();
        for bot in &mut self.bots {
            if get_str(bot, "voice").is_some_and(|v| !v.is_empty()) {
                bot.shift_remove("voice");
                if let Some(id) = get_str(bot, "id") {
                    changed_ids.push(id.to_owned());
                }
            }
        }
        if changed_ids.is_empty() {
            return Ok(0);
        }
        if let Err(err) = self.save_bots() {
            self.bots = before;
            return Err(err);
        }
        for id in &changed_ids {
            let _ = self.emit_bot(id, None);
        }
        Ok(changed_ids.len())
    }

    /// Updates the greeting language used for new bots (`server/config.ts`).
    pub fn update_language(&mut self, language: &str) {
        const GREETING_LANGUAGES: [&str; 7] = ["en", "es", "pt-br", "ko", "zh-tw", "zh", "it"];
        let lower = language.to_ascii_lowercase();
        self.language = if GREETING_LANGUAGES.contains(&lower.as_str()) {
            lower
        } else {
            "en".to_owned()
        };
    }

    pub fn delete_bot(&mut self, id: &str) -> Res<bool> {
        let Some(index) = self.bot_index(id) else {
            return Ok(false);
        };
        let bot = self.bots.remove(index);
        if let Err(error) = self.save_bots() {
            self.bots.insert(index, bot);
            return Err(error);
        }
        self.legacy_activities.remove(id);
        let mut thread_ids: Vec<String> = Vec::new();
        for thread_id in get_str(&bot, "threadId").into_iter().chain(
            tasks_of(&bot)
                .iter()
                .filter_map(Value::as_object)
                .filter_map(|task| get_str(task, "threadId")),
        ) {
            if !thread_ids.iter().any(|seen| seen == thread_id) {
                thread_ids.push(thread_id.to_owned());
            }
        }
        for thread_id in &thread_ids {
            self.db
                .delete_threads(std::slice::from_ref(thread_id), || Ok(()))
                .map_err(fail)?;
            self.forget_thread(thread_id);
        }
        let _ = std::fs::remove_dir_all(self.data_dir.join("workspaces").join(id));
        let _ = std::fs::remove_file(
            self.data_dir
                .join("memory-journal")
                .join(format!("{id}.ndjson")),
        );
        self.db.delete_bot_memory_files(id).map_err(fail)?;
        let _ = std::fs::remove_dir_all(self.data_dir.join("skill-state").join(id));
        let _ = std::fs::remove_dir_all(self.data_dir.join("bots").join(id));
        self.sent_threads.remove(id);
        self.broadcast(json!({ "kind": "bot.deleted", "botId": id }));
        Ok(true)
    }

    /// `titleTaskFromFirstMessage`.
    pub fn title_task_from_first_message(
        &mut self,
        bot_id: &str,
        text: &str,
        thread_id: &str,
    ) -> Res<bool> {
        let Some(task) = self.task_by_thread(bot_id, thread_id) else {
            return Ok(false);
        };
        let title = get_str(task, "title").unwrap_or("");
        if truthy(get(task, "titleFromFirstMessage"))
            || (title != words::UNTITLED_TASK && title != words::UNTITLED_THREAD)
        {
            return Ok(false);
        }
        let thread = thread_id.to_owned();
        let next = words::title_from_message(text);
        self.commit(bot_id, |bot| {
            if let Some(task) = task_of_mut(bot, &thread) {
                task.insert("title".into(), json!(next));
                task.insert("titleFromFirstMessage".into(), Value::Bool(true));
            }
        })?;
        self.emit_bot(bot_id, None)?;
        Ok(true)
    }

    /// `setTaskAskedAt`: when a person last wrote here.
    pub fn set_task_asked_at(&mut self, bot_id: &str, thread_id: &str, at: i64) -> Res<()> {
        let Some(task) = self.task_mut(bot_id, thread_id) else {
            return Ok(());
        };
        if get_i64(task, "askedAt").unwrap_or(-1) >= at {
            return Ok(());
        }
        task.insert("askedAt".into(), json!(at));
        self.save_bots()?;
        self.emit_bot(bot_id, Some(thread_id))
    }

    /// `setTaskActivity`.
    pub fn set_task_activity(&mut self, bot_id: &str, thread_id: &str, activity: &str) -> Res<()> {
        self.set_task_activity_no_turn(bot_id, thread_id, activity, false)
    }

    /// `setTaskActivity(botId, threadId, activity, noTurnRunning)` (`server/store.ts:1619-1637`).
    /// When `no_turn_running` is true (an idle conversation resting on a persistent question card),
    /// `activity` becomes `"waiting-on-you"` while `busy` stays `false`.
    pub fn set_task_activity_no_turn(
        &mut self,
        bot_id: &str,
        thread_id: &str,
        activity: &str,
        no_turn_running: bool,
    ) -> Res<()> {
        let Some(task) = self.task_mut(bot_id, thread_id) else {
            return Ok(());
        };
        let busy = activity_is_busy(activity) && !no_turn_running;
        if get_str(task, "activity").unwrap_or("idle") == activity && get_bool(task, "busy") == busy
        {
            return Ok(());
        }
        let was_busy = get_bool(task, "busy");
        task.insert("activity".into(), json!(activity));
        task.insert("busy".into(), Value::Bool(busy));
        if busy && !was_busy {
            task.insert("turnStartedAt".into(), json!(now_ms()));
        } else if !busy {
            delete(task, "turnStartedAt");
        }
        self.refresh_bot_activity(bot_id);
        self.emit_bot(bot_id, Some(thread_id))
    }

    /// `refreshBotActivity`.
    fn refresh_bot_activity(&mut self, bot_id: &str) {
        let legacy_activity = self.legacy_activities.get(bot_id).cloned();
        let Some(index) = self.bot_index(bot_id) else {
            return;
        };
        let bot = &mut self.bots[index];
        let mut activities: Vec<String> = legacy_activity.iter().cloned().collect();
        activities.extend(
            tasks_of(bot)
                .iter()
                .filter_map(Value::as_object)
                .filter_map(|t| get_str(t, "activity").map(str::to_owned)),
        );
        let activity = ["waiting-on-you", "no-signal", "working", "dead"]
            .into_iter()
            .find(|a| activities.iter().any(|b| b == a))
            .unwrap_or("idle");
        let busy = activity_is_busy(legacy_activity.as_deref().unwrap_or("idle"))
            || tasks_of(bot)
                .iter()
                .filter_map(Value::as_object)
                .any(|t| get_bool(t, "busy"));
        bot.insert("activity".into(), json!(activity));
        bot.insert("busy".into(), Value::Bool(busy));
    }

    /// `setResumeCursor`: the engine session a thread continues in.
    pub fn set_resume_cursor(
        &mut self,
        bot_id: &str,
        instance_id: &str,
        cursor: &str,
        thread_id: &str,
    ) -> Res<()> {
        let Some(index) = self.bot_index(bot_id) else {
            return Ok(());
        };
        let bot = &mut self.bots[index];
        let mirrored = get_str(bot, "threadId") == Some(thread_id);
        let cursor = json!(cursor);
        let task_has = task_of(bot, thread_id)
            .and_then(|t| t.get("resumeCursors"))
            .and_then(|c| c.get(instance_id))
            == Some(&cursor);
        let bot_has = bot.get("resumeCursors").and_then(|c| c.get(instance_id)) == Some(&cursor);
        if task_has && (!mirrored || bot_has) {
            return Ok(());
        }
        let has_task = task_of(bot, thread_id).is_some();
        if let Some(Value::Object(cursors)) =
            task_of_mut(bot, thread_id).and_then(|t| t.get_mut("resumeCursors"))
        {
            cursors.insert(instance_id.to_owned(), cursor.clone());
        }
        if mirrored && let Some(Value::Object(cursors)) = bot.get_mut("resumeCursors") {
            cursors.insert(instance_id.to_owned(), cursor);
        }
        self.save_bots()?;
        self.emit_bot(bot_id, has_task.then_some(thread_id))
    }

    /// `pinTaskCwd`: the folder a thread's engine session starts in, fixed the first time it runs.
    pub fn pin_task_cwd(
        &mut self,
        bot_id: &str,
        thread_id: &str,
        fallback_cwd: &str,
    ) -> Res<Option<String>> {
        let Some(bot) = self.bot(bot_id) else {
            return Ok(None);
        };
        let Some(task) = task_of(bot, thread_id) else {
            return Ok(None);
        };
        if let Some(cwd) = get(task, "cwd") {
            return Ok(cwd.as_str().map(str::to_owned));
        }
        let fresh = task
            .get("resumeCursors")
            .and_then(Value::as_object)
            .is_none_or(Obj::is_empty);
        let cwd = if fresh {
            Some(get_str(bot, "cwd").unwrap_or(fallback_cwd).to_owned())
        } else {
            None
        };
        let (thread, pinned) = (thread_id.to_owned(), cwd.clone());
        self.commit(bot_id, |bot| {
            if let Some(task) = task_of_mut(bot, &thread) {
                task.insert("cwd".into(), pinned.map_or(Value::Null, Value::String));
            }
        })?;
        self.emit_bot(bot_id, Some(thread_id))?;
        Ok(cwd)
    }

    /// `patchTask`: the named fields in `TASK_PATCH_FIELDS` order, then the rules that follow them.
    pub fn patch_task(&mut self, bot_id: &str, thread_id: &str, patch: &Obj) -> Res<()> {
        if self.task_by_thread(bot_id, thread_id).is_none() {
            return Ok(());
        }
        let (thread, patch) = (thread_id.to_owned(), patch.clone());
        self.commit(bot_id, |bot| {
            let open = get_str(bot, "threadId") == Some(thread.as_str());
            if let Some(task) = task_of_mut(bot, &thread) {
                for key in TASK_PATCH_FIELDS {
                    if let Some(value) = patch.get(key) {
                        task.insert(key.to_owned(), value.clone());
                    }
                }
                // Marked unread, a thread snoozed until new activity wakes.
                if get_i64(task, "snoozedUntil") == Some(0)
                    && patch.get("unread") == Some(&Value::Bool(true))
                {
                    task.insert("snoozedUntil".into(), undefined());
                }
                if let Some(title) = get_str(&patch, "title") {
                    task.insert("title".into(), json!(words::thread_title_from(Some(title))));
                }
                if patch.contains_key("pinned") && task.get("pinned") != Some(&Value::Bool(true)) {
                    delete(task, "pinned");
                }
                if truthy(get(task, "routineRunId")) {
                    task.insert("unread".into(), Value::Bool(false));
                }
            }
            if open && let Some(task) = task_of(bot, &thread).cloned() {
                mirror_active_task(bot, &task);
            }
            let unread = any_task_unread(bot);
            bot.insert("unread".into(), Value::Bool(unread));
        })?;
        self.emit_bot(bot_id, Some(thread_id))
    }

    /// `suggestTaskLink`: the last change request a reply names becomes the thread's link, unless a
    /// person set or removed one.
    pub fn suggest_task_link(&mut self, bot_id: &str, thread_id: &str, text: &str) -> Res<()> {
        let Some(url) = words::last_change_request_url(text) else {
            return Ok(());
        };
        let Some(task) = self.task_by_thread(bot_id, thread_id) else {
            return Ok(());
        };
        let link = get_str(task, "link").filter(|link| !link.is_empty());
        let automatic = get(task, "linkAuto");
        if automatic == Some(&Value::Bool(false))
            || (link.is_some() && !truthy(automatic))
            || link == Some(url.as_str())
        {
            return Ok(());
        }
        self.patch_task(
            bot_id,
            thread_id,
            &obj(json!({ "link": url, "linkAuto": true })),
        )
    }

    /// `markTaskDispatched` and its like: a thread's field that is saved and never announced.
    pub fn patch_task_quietly(
        &mut self,
        bot_id: &str,
        thread_id: &str,
        key: &str,
        value: Value,
    ) -> Res<()> {
        let Some(task) = self.task_mut(bot_id, thread_id) else {
            return Ok(());
        };
        task.insert(key.to_owned(), value);
        self.save_bots()
    }

    /// `addTaskUsage`: a turn's tokens and cost added to the thread's running totals.
    pub fn add_task_usage(
        &mut self,
        bot_id: &str,
        thread_id: &str,
        usage: Option<(i64, i64, Option<i64>)>,
        cost: Option<f64>,
        context_tokens: Option<i64>,
        context_window: Option<i64>,
    ) -> Res<()> {
        let Some(task) = self.task_mut(bot_id, thread_id) else {
            return Ok(());
        };
        let prev = get(task, "usage")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        // Providers occasionally report NaN or a negative on a partial turn.
        let clean_count = |n: Option<f64>| {
            n.filter(|n| n.is_finite())
                .map_or(0.0, |n| n.trunc().max(0.0))
        };
        let number = |map: &Obj, key: &str| get(map, key).and_then(Value::as_f64);
        let (turn_input, turn_output, turn_cached) = match usage {
            Some((input, output, cached)) => (
                Some(input as f64),
                Some(output as f64),
                cached.map(|cached| cached as f64),
            ),
            None => (None, None, None),
        };
        let cost = cost.filter(|cost| cost.is_finite());
        let prev_cost = number(&prev, "costUsd");
        let cached_known = number(&prev, "cachedInput").is_some() || turn_cached.is_some();
        let prev_input = clean_count(number(&prev, "input"));
        let input = clean_count(turn_input);
        let output = clean_count(turn_output);
        let cached = clean_count(number(&prev, "cachedInput")).min(prev_input)
            + clean_count(turn_cached).min(input);
        let tokens = clean_count(context_tokens.map(|tokens| tokens as f64));
        let window = clean_count(context_window.map(|window| window as f64));

        let mut next = obj(
            json!({ "input": prev_input + input, "output": number(&prev, "output").unwrap_or(0.0) + output }),
        );
        if cached_known {
            next.insert("cachedInput".into(), json!(cached));
        }
        next.insert(
            "costUsd".into(),
            match cost {
                None => prev_cost.map_or(Value::Null, |cost| json!(cost)),
                Some(cost) => json!(prev_cost.unwrap_or(0.0) + cost),
            },
        );
        next.insert(
            "turns".into(),
            json!(number(&prev, "turns").unwrap_or(0.0) + 1.0),
        );
        let mut last = obj(json!({ "input": input, "output": output }));
        if let Some(turn_cached) = turn_cached {
            last.insert(
                "cachedInput".into(),
                json!(clean_count(Some(turn_cached)).min(input)),
            );
        }
        last.insert(
            "costUsd".into(),
            cost.map_or(Value::Null, |cost| json!(cost)),
        );
        next.insert("lastTurn".into(), Value::Object(last));
        if tokens > 0.0 {
            let mut context = obj(json!({ "tokens": tokens }));
            if window > 0.0 {
                context.insert("window".into(), json!(window));
            }
            next.insert("context".into(), Value::Object(context));
        } else if let Some(context) = get(&prev, "context").filter(|context| truthy(Some(context)))
        {
            next.insert("context".into(), context.clone());
        }
        task.insert("usage".into(), Value::Object(next));
        self.save_bots()?;
        self.emit_bot(bot_id, Some(thread_id))
    }

    /// The coordinator's `changed` for a direct thread (`server/index.ts`): a turn's coordination began
    /// or ended, and the bot is shown again whether or not anything a client sees moved.
    pub fn coordination_changed(&mut self, bot_id: &str, thread_id: &str) -> Res<()> {
        self.emit_bot(bot_id, Some(thread_id))
    }

    // ---- the notification feed ------------------------------------------------------------------

    /// `logNotification`: a failed write is logged and the entry still returned, so the live frame is never lost.
    pub fn log_notification(&self, notification: &Obj) -> Obj {
        let mut entry = notification.clone();
        let (id, at) = (new_id(), now_ms());
        assign(
            &mut entry,
            &obj(json!({ "id": id, "at": at, "read": false })),
        );
        let text = |key: &str| get_str(notification, key).unwrap_or("").to_owned();
        let row = NotificationEntry {
            id,
            at,
            kind: text("kind"),
            bot_id: text("botId"),
            bot_name: text("botName"),
            thread_id: text("threadId"),
            group_id: get_str(notification, "groupId").map(str::to_owned),
            title: text("title"),
            body: text("body"),
            avatar_url: get_str(notification, "avatarUrl").map(str::to_owned),
            for_person: None,
            read: false,
        };
        if let Err(error) = self.db.insert_notification(&row) {
            eprintln!("[notify] could not save the notification to the feed: {error}");
        }
        entry
    }

    /// `switchTask`: the thread becomes the bot's open one.
    pub fn switch_task(&mut self, bot_id: &str, thread_id: &str) -> Res<bool> {
        let Some(task) = self.task_by_thread(bot_id, thread_id).cloned() else {
            return Ok(false);
        };
        self.commit(bot_id, |bot| mirror_active_task(bot, &task))?;
        self.emit_bot(bot_id, None)?;
        Ok(true)
    }

    /// `readThreadNotifications`: opening a conversation reads the notifications about it, and every
    /// open app drops them.
    pub fn read_thread_notifications(&mut self, thread_id: &str) -> Res<()> {
        self.read_thread_notifications_for(thread_id, &VisibleSet::all(), true)
    }

    /// `readThreadNotifications(threadId, broadcast, notificationListed(auth))`
    /// (`server/routes/tasks.ts:257`): marks ONLY unread notifications on `thread_id` that are
    /// visible to the caller (leaving admin-only `spend` notifications unread for non-admins).
    pub fn read_thread_notifications_for(
        &mut self,
        thread_id: &str,
        visible: &VisibleSet,
        is_admin: bool,
    ) -> Res<()> {
        let ids: Vec<String> = self
            .db
            .recent_notifications(NOTIFICATION_LOG_LIMIT)
            .map_err(fail)?
            .into_iter()
            .filter(|entry| {
                entry.thread_id == thread_id
                    && !entry.read
                    && self.notification_listed(entry, visible, is_admin)
            })
            .map(|entry| entry.id)
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        self.db.mark_notifications_read(&ids).map_err(fail)?;
        self.broadcast(json!({ "kind": "notifications.read", "threadId": thread_id, "ids": ids }));
        Ok(())
    }

    /// `notificationListedFor(threadShown)` predicate (`server/routes/notifications.ts:31-41`,
    /// `server/index.ts:1131`, `server/host/visibility-host.ts:61-64`):
    /// - `kind == "spend"` requires `ownerOrAdmin(auth)` (`is_admin`).
    /// - Non-empty `threadId` requires `!visible.hides(threadId)` (hides notifications of hidden
    ///   bots' threads while preserving workspace-level `""` and orphaned thread rows on a
    ///   personal server).
    fn notification_listed(
        &self,
        row: &openmausbot_storage::db::NotificationEntry,
        visible: &VisibleSet,
        is_admin: bool,
    ) -> bool {
        (row.kind != "spend" || is_admin)
            && (row.thread_id.is_empty() || !visible.hides(&row.thread_id, &self.bots))
    }

    /// `POST /api/notifications/read-all`: every unread entry of the feed for the owner.
    pub fn read_all_notifications(&mut self) -> Res<()> {
        self.read_all_notifications_for(&VisibleSet::all(), true)
    }

    /// `POST /api/notifications/read-all` filtered by `notificationListedFor(threadShown)`
    /// (`server/routes/notifications.ts:57-61`): marks ONLY unread notifications visible to the
    /// caller as read, leaving hidden-bot and admin-only `spend` notifications untouched.
    pub fn read_all_notifications_for(&mut self, visible: &VisibleSet, is_admin: bool) -> Res<()> {
        let unread: Vec<String> = self
            .db
            .recent_notifications(NOTIFICATION_LOG_LIMIT)
            .map_err(fail)?
            .into_iter()
            .filter(|entry| self.notification_listed(entry, visible, is_admin) && !entry.read)
            .map(|entry| entry.id)
            .collect();
        if unread.is_empty() {
            return Ok(());
        }
        self.db.mark_notifications_read(&unread).map_err(fail)
    }

    /// `POST /api/notifications/{id}/read` for the owner; `false` when the feed has no such entry.
    pub fn read_notification(&mut self, id: &str) -> Res<bool> {
        self.read_notification_for(id, &VisibleSet::all(), true)
    }

    /// `POST /api/notifications/{id}/read` filtered by `notificationListedFor(threadShown)`
    /// (`server/routes/notifications.ts:62-66`): returns `false` (404 identical to missing id)
    /// when `id` is absent OR hidden from the caller, without modifying the database.
    pub fn read_notification_for(
        &mut self,
        id: &str,
        visible: &VisibleSet,
        is_admin: bool,
    ) -> Res<bool> {
        let listed = self
            .db
            .recent_notifications(NOTIFICATION_LOG_LIMIT)
            .map_err(fail)?
            .iter()
            .any(|entry| self.notification_listed(entry, visible, is_admin) && entry.id == id);
        if listed {
            self.db
                .mark_notifications_read(&[id.to_owned()])
                .map_err(fail)?;
        }
        Ok(listed)
    }

    /// `recentNotificationLog` as `GET /api/notifications` sends it for the owner.
    pub fn recent_notifications(&self) -> Res<Vec<Value>> {
        self.recent_notifications_for(&VisibleSet::all(), true)
    }

    /// `recentNotificationLog` filtered by `notificationListedFor(threadShown)`
    /// (`server/routes/notifications.ts:31-54`, `server/index.ts:1131`,
    /// `server/host/visibility-host.ts:61-64`).
    pub fn recent_notifications_for(
        &self,
        visible: &VisibleSet,
        is_admin: bool,
    ) -> Res<Vec<Value>> {
        let rows = self
            .db
            .recent_notifications(NOTIFICATION_LOG_LIMIT)
            .map_err(fail)?;
        Ok(rows
            .into_iter()
            .filter(|row| self.notification_listed(row, visible, is_admin))
            .map(|row| {
                let mut entry = obj(json!({ "id": row.id, "at": row.at, "kind": row.kind, "botId": row.bot_id, "botName": row.bot_name, "threadId": row.thread_id }));
                if let Some(group) = row.group_id.filter(|g| !g.is_empty()) {
                    entry.insert("groupId".into(), json!(group));
                }
                entry.insert("title".into(), json!(row.title));
                entry.insert("body".into(), json!(row.body));
                if let Some(avatar) = row.avatar_url.filter(|a| !a.is_empty()) {
                    entry.insert("avatarUrl".into(), json!(avatar));
                }
                if let Some(person) = row.for_person.filter(|p| !p.is_empty()) {
                    entry.insert("forPerson".into(), json!(person));
                }
                entry.insert("read".into(), Value::Bool(row.read));
                Value::Object(entry)
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::visibility::{BotVisibility, Viewer, VisibleSet};

    fn synthetic_bot(id: &str, thread_id: &str, name: &str, visibility: Option<Value>) -> Value {
        let mut bot = obj(json!({
            "id": id,
            "name": name,
            "threadId": thread_id,
            "color": "green",
            "mascotBody": "round",
            "modelSelection": { "instanceId": "claude", "model": "claude-sonnet-5" },
            "autoApprove": false,
            "soul": "",
            "unread": false,
            "createdAt": 1_790_000_000_000_i64,
            "tasks": [{
                "threadId": thread_id,
                "title": "Main chat",
                "createdAt": 1_790_000_000_000_i64,
                "updatedAt": 1_790_000_000_000_i64,
                "resumeCursors": {},
                "unread": false,
            }],
        }));
        if let Some(vis) = visibility {
            bot.insert("visibility".into(), vis);
        }
        Value::Object(bot)
    }

    #[test]
    fn store_preserves_visibility_field_types_across_migration_admin_save_and_reopen() {
        let dir = std::env::temp_dir().join(format!("orb-store-vis-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Intentionally omit `soulHash` so `load_saved_bots` triggers `migrated = true` ->
        // `save_bots()` on first `Store::open`, verifying loader migration also preserves types.
        let seed = vec![
            synthetic_bot("b-missing", "t-missing", "Missing", None),
            synthetic_bot("b-null", "t-null", "NullVis", Some(Value::Null)),
            synthetic_bot(
                "b-everyone",
                "t-everyone",
                "Public",
                Some(json!("everyone")),
            ),
            synthetic_bot("b-admins", "t-admins", "Admins", Some(json!("admins"))),
            synthetic_bot(
                "b-people",
                "t-people",
                "People",
                Some(json!({ "people": ["alice@example.test", "@corp.test"] })),
            ),
            synthetic_bot(
                "b-empty-people",
                "t-empty-people",
                "EmptyPeople",
                Some(json!({ "people": [] })),
            ),
            synthetic_bot(
                "b-dollar-undef",
                "t-dollar-undef",
                "DollarUndef",
                Some(json!({ "$undefined": true })),
            ),
            synthetic_bot(
                "b-extra-undef",
                "t-extra-undef",
                "ExtraUndef",
                Some(json!({
                    "people": ["alice@example.test"],
                    "extra": { "$undefined": true }
                })),
            ),
            synthetic_bot(
                "b-item-undef",
                "t-item-undef",
                "ItemUndef",
                Some(json!({
                    "people": ["alice@example.test", { "$undefined": true }]
                })),
            ),
            synthetic_bot(
                "b-invalid-obj",
                "t-invalid-obj",
                "InvalidObj",
                Some(json!({ "unexpected": 1 })),
            ),
        ];
        std::fs::write(
            dir.join("bots.json"),
            serde_json::to_string_pretty(&seed).unwrap(),
        )
        .unwrap();

        let default_sel = obj(json!({ "instanceId": "claude", "model": "claude-sonnet-5" }));
        let open_store = || {
            Store::open(
                dir.clone(),
                EventHub::new("test", std::time::Duration::from_secs(60)),
                default_sel.clone(),
                "en".to_owned(),
                None,
            )
            .expect("open store")
        };

        let assert_permissions = |store: &Store, stage: &str| {
            assert_eq!(
                store.bot_visibility("b-missing"),
                Some(StoredVisibility::Missing),
                "{stage}"
            );
            assert_eq!(
                store.bot_visibility("b-null"),
                Some(StoredVisibility::Present(Value::Null)),
                "{stage}"
            );
            assert_eq!(
                store.bot_visibility("b-everyone"),
                Some(StoredVisibility::Present(json!("everyone"))),
                "{stage}"
            );
            assert_eq!(
                store.bot_visibility("b-admins"),
                Some(StoredVisibility::Present(json!("admins"))),
                "{stage}"
            );
            assert_eq!(
                store.bot_visibility("b-people"),
                Some(StoredVisibility::Present(
                    json!({ "people": ["alice@example.test", "@corp.test"] })
                )),
                "{stage}"
            );
            assert_eq!(
                store.bot_visibility("b-dollar-undef"),
                Some(StoredVisibility::Present(json!({ "$undefined": true }))),
                "{stage}"
            );
            assert_eq!(
                store.bot_visibility("b-extra-undef"),
                Some(StoredVisibility::Present(json!({
                    "people": ["alice@example.test"],
                    "extra": { "$undefined": true }
                }))),
                "{stage}"
            );
            assert_eq!(
                store.bot_visibility("b-item-undef"),
                Some(StoredVisibility::Present(json!({
                    "people": ["alice@example.test", { "$undefined": true }]
                }))),
                "{stage}"
            );
            assert_eq!(
                store.bot_visibility("b-invalid-obj"),
                Some(StoredVisibility::Present(json!({ "unexpected": 1 }))),
                "{stage}"
            );

            for (id, expected) in [
                ("b-missing", BotVisibility::Everyone),
                ("b-null", BotVisibility::Everyone),
                ("b-everyone", BotVisibility::Everyone),
                ("b-admins", BotVisibility::Admins),
                (
                    "b-people",
                    BotVisibility::People(vec![
                        "alice@example.test".to_owned(),
                        "@corp.test".to_owned(),
                    ]),
                ),
                ("b-empty-people", BotVisibility::Admins),
                ("b-dollar-undef", BotVisibility::Admins),
                ("b-extra-undef", BotVisibility::Admins),
                ("b-item-undef", BotVisibility::Admins),
                ("b-invalid-obj", BotVisibility::Admins),
            ] {
                assert_eq!(
                    store.bot_visibility(id).unwrap().effective(),
                    expected,
                    "{stage} effective({id})"
                );
            }

            let anon = VisibleSet::new(&store.bots, Viewer::Member { email: None });
            assert!(!anon.everything(), "{stage}");
            let alice = VisibleSet::new(
                &store.bots,
                Viewer::Member {
                    email: Some("alice@example.test".to_owned()),
                },
            );
            assert!(!alice.everything(), "{stage}");
            let admin = VisibleSet::new(&store.bots, Viewer::All);
            assert!(admin.everything(), "{stage}");

            for id in ["b-missing", "b-null", "b-everyone"] {
                let bot = store.bot(id).unwrap();
                assert!(anon.bot(bot), "{stage} anon sees {id}");
                assert!(alice.bot(bot), "{stage} alice sees {id}");
                assert!(admin.bot(bot), "{stage} admin sees {id}");
            }
            let people_bot = store.bot("b-people").unwrap();
            assert!(!anon.bot(people_bot), "{stage} anon hides b-people");
            assert!(alice.bot(people_bot), "{stage} alice sees b-people");
            assert!(admin.bot(people_bot), "{stage} admin sees b-people");

            for id in [
                "b-admins",
                "b-empty-people",
                "b-dollar-undef",
                "b-extra-undef",
                "b-item-undef",
                "b-invalid-obj",
            ] {
                let bot = store.bot(id).unwrap();
                assert!(!anon.bot(bot), "{stage} anon hides {id}");
                assert!(!alice.bot(bot), "{stage} alice hides {id}");
                assert!(admin.bot(bot), "{stage} admin sees {id}");
            }
        };

        // 1) Initial load (including `load_saved_bots` migration write).
        let mut store = open_store();
        assert_permissions(&store, "after-open-migration");

        // 2) Normal admin saves: `patch_bot`, `patch_bot_profile`, `create_task`, `save_bots`.
        store
            .patch_bot(
                "b-dollar-undef",
                &obj(json!({ "name": "DollarUndef Renamed", "color": "teal" })),
            )
            .unwrap();
        store
            .patch_bot_profile(
                "b-extra-undef",
                &obj(json!({ "title": "Updated Title", "soul": "Be careful." })),
            )
            .unwrap();
        store
            .patch_bot("b-item-undef", &obj(json!({ "pinned": true })))
            .unwrap();
        store
            .patch_bot("b-null", &obj(json!({ "name": "NullVis Renamed" })))
            .unwrap();
        store
            .create_task("b-dollar-undef", Some("Follow-up"), false, None)
            .unwrap();
        store.save_bots().unwrap();
        assert_permissions(&store, "after-admin-saves");

        // 3) Inspect raw `bots.json` on disk: every stored visibility value kept its exact JSON
        //    presence & shape (no stripped keys, no array items turned into `null`).
        let disk_text = std::fs::read_to_string(dir.join("bots.json")).unwrap();
        let disk_bots: Vec<Value> = serde_json::from_str(&disk_text).unwrap();
        let disk_vis = |id: &str| {
            disk_bots
                .iter()
                .find(|b| b["id"] == id)
                .unwrap()
                .as_object()
                .unwrap()
                .get("visibility")
                .cloned()
        };
        assert_eq!(disk_vis("b-missing"), None);
        assert_eq!(disk_vis("b-null"), Some(Value::Null));
        assert_eq!(disk_vis("b-everyone"), Some(json!("everyone")));
        assert_eq!(disk_vis("b-admins"), Some(json!("admins")));
        assert_eq!(
            disk_vis("b-dollar-undef"),
            Some(json!({ "$undefined": true }))
        );
        assert_eq!(
            disk_vis("b-extra-undef"),
            Some(json!({
                "people": ["alice@example.test"],
                "extra": { "$undefined": true }
            }))
        );
        assert_eq!(
            disk_vis("b-item-undef"),
            Some(json!({
                "people": ["alice@example.test", { "$undefined": true }]
            }))
        );
        assert_eq!(disk_vis("b-invalid-obj"), Some(json!({ "unexpected": 1 })));

        // 4) Reopen from disk: permissions must not widen.
        drop(store);
        let mut reopened = open_store();
        assert_permissions(&reopened, "after-reopen");

        // 5) Wire/shown serialization for admin preserves raw `visibility`; member strips it.
        let admin_shown = reopened
            .shown_bot_for("b-dollar-undef", Some(0), &VisibleSet::all())
            .unwrap();
        assert_eq!(admin_shown["visibility"], json!({ "$undefined": true }));
        let admin_extra = reopened
            .shown_bot_for("b-extra-undef", Some(0), &VisibleSet::all())
            .unwrap();
        assert_eq!(
            admin_extra["visibility"],
            json!({
                "people": ["alice@example.test"],
                "extra": { "$undefined": true }
            })
        );
        let admin_public = reopened.public_bot("b-item-undef").unwrap();
        assert_eq!(
            admin_public["visibility"],
            json!({ "people": ["alice@example.test", { "$undefined": true }] })
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_default_bot_recognizes_legacy_boolean_strips_duplicates_and_ignores_team_person() {
        let dir =
            std::env::temp_dir().join(format!("orb-store-default-bot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let make_bot = |id: &str, name: &str, created_at: i64, extra: Value| {
            let mut b = json!({
                "id": id,
                "name": name,
                "threadId": format!("t-{id}"),
                "color": "green",
                "mascotBody": "round",
                "modelSelection": { "instanceId": "claude", "model": "claude-sonnet-5" },
                "autoApprove": false,
                "soul": "",
                "soulHash": soul_hash(""),
                "unread": false,
                "createdAt": created_at,
                "tasks": [{
                    "threadId": format!("t-{id}"),
                    "title": "Main chat",
                    "createdAt": created_at,
                    "updatedAt": created_at,
                    "resumeCursors": {},
                    "unread": false,
                }]
            });
            if let (Some(dst), Some(src)) = (b.as_object_mut(), extra.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
            b
        };
        let bots = json!([
            // Team Cloud personal MausBot (non-empty person) must not be treated as place default.
            make_bot(
                "b-team",
                "Alice MausBot",
                1000,
                json!({ "defaultBot": { "person": "alice@example.com" } })
            ),
            // Newer object default bot: stripped because legacy boolean bot below is older.
            make_bot(
                "b-newer",
                "Newer MausBot",
                3000,
                json!({ "defaultBot": {}, "sidebarHidden": true })
            ),
            // Older legacy boolean defaultBot: true -> kept intact in bots.json & recorded in default-bot.json.
            make_bot("b-legacy", "MausBot", 2000, json!({ "defaultBot": true })),
        ]);
        std::fs::write(dir.join("bots.json"), serde_json::to_string(&bots).unwrap()).unwrap();

        let hub = openmausbot_runtime::hub::EventHub::new(
            "test0000".to_owned(),
            std::time::Duration::from_secs(15),
        );
        let default_selection = obj(json!({ "instanceId": "claude", "model": "claude-sonnet-5" }));
        let _store =
            Store::open(dir.clone(), hub, default_selection, "en".to_owned(), None).unwrap();

        // `default-bot.json` written with mode 0o600, compact JSON (no trailing newline).
        let ledger_path = dir.join("default-bot.json");
        let ledger = std::fs::read_to_string(&ledger_path).unwrap();
        assert_eq!(ledger, r#"{"v":1,"places":{"":"b-legacy"}}"#);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&ledger_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // `bots.json` keeps `defaultBot: true` on `b-legacy`, clears `defaultBot`/`sidebarHidden`
        // on duplicate `b-newer`, and leaves Team Cloud `b-team` untouched.
        let disk_bots: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(dir.join("bots.json")).unwrap()).unwrap();
        let by_id = |id: &str| disk_bots.iter().find(|b| b["id"] == id).unwrap();
        assert_eq!(by_id("b-legacy").get("defaultBot"), Some(&json!(true)));
        assert_eq!(by_id("b-newer").get("defaultBot"), None);
        assert_eq!(by_id("b-newer").get("sidebarHidden"), None);
        assert_eq!(
            by_id("b-team").get("defaultBot"),
            Some(&json!({ "person": "alice@example.com" }))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
