//! Personal-server bot visibility, member response narrowing, and read-only department listing
//! (`server/bot-visibility.ts`, `server/host/visibility-host.ts`, `shared/bot-access.ts`,
//! `server/section-context.ts`).
//!
//! On a personal self-hosted place (`CLOUD_TEAM == false`), the loopback owner and paired `admin`
//! sessions see every bot, its `visibility` and `vpsAlias`, and every department (`Viewer::All`).
//! A paired `client`-only session is a `Viewer::Member`: it sees only bots permitted by
//! `stored_visibility` (unrecognised or empty `people` lists fail closed to `"admins"`), never
//! receives `vpsAlias` (and never receives `visibility` once any bot is restricted), and sees only
//! departments that contain a visible bot when any bot is restricted.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use openmausbot_runtime::hub::{FrameFilter, FrameLookup, MemberPayload};
use openmausbot_runtime::replay::event_frame;
use serde_json::{Value, json};

use crate::js::{Obj, assign, get, get_str, slice_utf16, trim, truthy, utf16_len};
use crate::store::Store;

/// `MAX_VISIBILITY_PEOPLE` (`server/bot-visibility.ts:37`).
pub const MAX_VISIBILITY_PEOPLE: usize = 500;
const MAX_ENTRY_UTF16_LEN: usize = 320;
/// `SECTION_CONTEXT_MAX_BYTES` (`server/section-context.ts:12`).
#[cfg(test)]
use crate::section_context::SECTION_CONTEXT_MAX_BYTES;

/// Who is reading a bot list on a personal server (`server/host/visibility-host.ts:26-30`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Viewer {
    /// Loopback owner or paired `admin` session on a personal server (`SEES_EVERYTHING`).
    All,
    /// Paired non-admin (`client`-only) session.
    Member { email: Option<String> },
}

/// Presence and raw JSON value of a bot's persisted `visibility` field.
///
/// Captures the exact on-disk presence (`Missing` = JavaScript `undefined`) and JSON value
/// (`Present`, including `null`, strings, or valid/unsupported objects such as
/// `{"$undefined": true}`), so permission checks never confuse a stored JSON object with an
/// internal missing-slot sentinel.
#[derive(Debug, Clone, PartialEq)]
pub enum StoredVisibility {
    /// The `visibility` field is absent on the bot record (JS `undefined`).
    Missing,
    /// The `visibility` field is explicitly present with this raw JSON value.
    Present(Value),
}

impl StoredVisibility {
    /// Reads the raw stored `visibility` field directly from a bot object without filtering
    /// internal sentinels.
    pub fn from_bot(bot: &Obj) -> Self {
        match bot.get("visibility") {
            None => Self::Missing,
            Some(value) => Self::Present(value.clone()),
        }
    }

    pub fn as_value(&self) -> Option<&Value> {
        match self {
            Self::Missing => None,
            Self::Present(value) => Some(value),
        }
    }

    pub fn effective(&self) -> BotVisibility {
        stored_visibility(self.as_value())
    }

    pub fn is_restricted(&self) -> bool {
        is_restricted(self.as_value())
    }
}

/// Normalized `BotVisibility` (`server/bot-visibility.ts:43-68`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotVisibility {
    Everyone,
    Admins,
    People(Vec<String>),
}

/// `/^(?:[^\s@,;<>"]+@[^\s@,;<>"]+\.[^\s@,;<>"]+|@[^\s@,;<>"]+\.[^\s@,;<>"]+)$/`
/// (`server/bot-visibility.ts:38`) with ECMAScript `\s` whitespace semantics.
fn entry_valid(entry: &str) -> bool {
    let mut at_index: Option<usize> = None;
    for (idx, ch) in entry.char_indices() {
        if auth_rs::js::is_space(ch) || matches!(ch, ',' | ';' | '<' | '>' | '"') {
            return false;
        }
        if ch == '@' {
            if at_index.is_some() {
                return false;
            }
            at_index = Some(idx);
        }
    }
    let Some(at) = at_index else {
        return false;
    };
    let domain = &entry[at + 1..];
    domain
        .char_indices()
        .any(|(idx, ch)| ch == '.' && idx > 0 && idx + 1 < domain.len())
}

/// `parseVisibility` (`server/bot-visibility.ts:43-60`).
pub fn parse_visibility(value: &Value) -> Result<BotVisibility, String> {
    if value.is_null() || value.as_str() == Some("everyone") {
        return Ok(BotVisibility::Everyone);
    }
    if value.as_str() == Some("admins") {
        return Ok(BotVisibility::Admins);
    }
    let invalid = || {
        format!(
            "visibility must be \"everyone\", \"admins\", or {{ \"people\": [email addresses] }} with at most {MAX_VISIBILITY_PEOPLE} entries"
        )
    };
    let Some(map) = value.as_object() else {
        return Err(invalid());
    };
    if map.len() != 1 {
        return Err(invalid());
    }
    let Some(items) = map.get("people").and_then(Value::as_array) else {
        return Err(invalid());
    };
    if items.len() > MAX_VISIBILITY_PEOPLE {
        return Err(invalid());
    }
    let mut raw_entries = Vec::with_capacity(items.len());
    for item in items {
        let Some(raw) = item.as_str() else {
            return Err(invalid());
        };
        if utf16_len(raw) > MAX_ENTRY_UTF16_LEN {
            return Err(invalid());
        }
        raw_entries.push(raw);
    }
    let mut people = Vec::new();
    for raw in raw_entries {
        let entry = trim(raw).to_lowercase();
        if entry.is_empty() {
            continue;
        }
        if !entry_valid(&entry) {
            let preview = slice_utf16(raw, 0, 80);
            return Err(format!("\"{preview}\" is not an email address or @domain"));
        }
        if !people.contains(&entry) {
            people.push(entry);
        }
    }
    if people.is_empty() {
        Ok(BotVisibility::Admins)
    } else {
        Ok(BotVisibility::People(people))
    }
}

/// `storedVisibility` (`server/bot-visibility.ts:63-68`): only missing (`None`), `null`, and
/// `"everyone"` are public by default; anything else — including unsupported JSON objects such as
/// `{"$undefined": true}` — fails closed to `"admins"`.
pub fn stored_visibility(value: Option<&Value>) -> BotVisibility {
    let Some(value) = value else {
        return BotVisibility::Everyone;
    };
    if value.is_null() || value.as_str() == Some("everyone") {
        return BotVisibility::Everyone;
    }
    if value.as_str() == Some("admins") {
        return BotVisibility::Admins;
    }
    parse_visibility(value).unwrap_or(BotVisibility::Admins)
}

/// `isRestricted` (`server/bot-visibility.ts:70-72`).
pub fn is_restricted(value: Option<&Value>) -> bool {
    stored_visibility(value) != BotVisibility::Everyone
}

/// `sameAudience` (`server/bot-visibility.ts:121-128`): two bots share the same audience iff
/// their normalized `storedVisibility` values match (order-independent set equality for `people`).
pub fn same_audience(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (stored_visibility(a), stored_visibility(b)) {
        (BotVisibility::Everyone, BotVisibility::Everyone)
        | (BotVisibility::Admins, BotVisibility::Admins) => true,
        (BotVisibility::People(left), BotVisibility::People(right)) => {
            left.len() == right.len() && right.iter().all(|entry| left.contains(entry))
        }
        _ => false,
    }
}

/// `entryMatches` (`packages/phone-protocol/src/bot-access.ts:49-51`).
pub fn entry_matches(entry: &str, email: &str) -> bool {
    if entry.starts_with('@') {
        email.ends_with(entry) && email.len() > entry.len()
    } else {
        entry == email
    }
}

/// `viewerSees` (`server/bot-visibility.ts:74-81`).
pub fn viewer_sees(viewer: &Viewer, visibility: Option<&Value>) -> bool {
    match viewer {
        Viewer::All => true,
        Viewer::Member { email } => match stored_visibility(visibility) {
            BotVisibility::Everyone => true,
            BotVisibility::Admins => false,
            BotVisibility::People(people) => email
                .as_deref()
                .map(|raw| trim(raw).to_lowercase())
                .is_some_and(|address| {
                    !address.is_empty()
                        && address.contains('@')
                        && people.iter().any(|entry| entry_matches(entry, &address))
                }),
        },
    }
}

/// Personal-server `VisibleSet` (`server/bot-visibility.ts:187-338`, `audiences == null`,
/// `groups == []`).
#[derive(Debug, Clone)]
pub struct VisibleSet {
    everything: bool,
    viewer: Viewer,
}

impl VisibleSet {
    pub fn all() -> Self {
        Self {
            everything: true,
            viewer: Viewer::All,
        }
    }

    pub fn new(bots: &[Obj], viewer: Viewer) -> Self {
        let everything = matches!(viewer, Viewer::All)
            || !bots
                .iter()
                .any(|bot| StoredVisibility::from_bot(bot).is_restricted());
        Self { everything, viewer }
    }

    pub fn everything(&self) -> bool {
        self.everything
    }

    pub fn is_member(&self) -> bool {
        matches!(self.viewer, Viewer::Member { .. })
    }

    /// `VisibleSet.bot` (`server/bot-visibility.ts:229-238`).
    pub fn bot(&self, bot: &Obj) -> bool {
        if self.everything {
            return true;
        }
        viewer_sees(&self.viewer, StoredVisibility::from_bot(bot).as_value())
    }

    /// `VisibleSet.bot(id)` (`server/bot-visibility.ts:229-238`) by bot id.
    pub fn bot_id(&self, bot_id: &str, bots: &[Obj]) -> bool {
        if self.everything || !self.is_member() {
            return true;
        }
        bots.iter()
            .find(|bot| get_str(bot, "id") == Some(bot_id))
            .is_some_and(|bot| self.bot(bot))
    }

    /// `VisibleSet.thread` (`server/bot-visibility.ts:268-275`) on a personal server
    /// (`audiences == null`, `groups == []`).
    pub fn thread(&self, thread_id: &str, bots: &[Obj]) -> bool {
        if self.everything {
            return true;
        }
        match bots.iter().find(|bot| bot_owns_thread(bot, thread_id)) {
            Some(bot) => self.bot(bot),
            None => !self.is_member(),
        }
    }

    /// `VisibleSet.hides` (`server/bot-visibility.ts:278-281`) on a personal server
    /// (`audiences == null`, `groups == []`): true only when a known bot owns `thread_id` and the
    /// viewer cannot see that bot.
    pub fn hides(&self, thread_id: &str, bots: &[Obj]) -> bool {
        if self.everything {
            return false;
        }
        bots.iter()
            .find(|bot| bot_owns_thread(bot, thread_id))
            .is_some_and(|bot| !self.bot(bot))
    }

    /// `subjectVisible({ kind: "thread", id }, visible)` (`server/host/visibility-host.ts:93-94`)
    /// between the auth gate and route dispatch (`server/index.ts:12566-12568`).
    pub fn thread_subject_visible(&self, thread_id: &str, bots: &[Obj]) -> bool {
        !self.hides(thread_id, bots)
    }

    /// `memberBot` (`server/bot-visibility.ts:418-424`) on a personal server
    /// (`filtersThreads == false`).
    ///
    /// - `Viewer::All`: returned unchanged.
    /// - `Viewer::Member` when `everything == true`: strips `vpsAlias` only (`withoutServerAlias`).
    /// - `Viewer::Member` when `everything == false`: strips both `visibility` and `vpsAlias`.
    pub fn member_bot(&self, mut bot: Obj) -> Obj {
        if !self.is_member() {
            return bot;
        }
        if self.everything {
            bot.shift_remove("vpsAlias");
            return bot;
        }
        bot.shift_remove("visibility");
        bot.shift_remove("vpsAlias");
        bot
    }

    /// `VisibleSet.sections` (`server/bot-visibility.ts:307-314`).
    pub fn sections(&self, all: &[String], bots: &[Obj]) -> Vec<String> {
        if self.everything || !self.is_member() {
            return all.to_vec();
        }
        let mut shown = HashSet::new();
        for bot in bots {
            if self.bot(bot) {
                shown.insert(section_key(get_str(bot, "section")));
            }
        }
        all.iter()
            .filter(|section| shown.contains(section_key(Some(section.as_str()))))
            .cloned()
            .collect()
    }

    /// `VisibleSet.attachment` (`server/bot-visibility.ts:323-337`) on a personal server.
    ///
    /// Refused only when every bot avatar or thread referencing `name` is hidden from this viewer;
    /// an unreferenced attachment (e.g. a member's own upload) is served.
    pub fn attachment(&self, name: &str, bots: &[Obj], threads_referencing: &[String]) -> bool {
        if self.everything {
            return true;
        }
        let url = format!("/api/attachments/{name}");
        let mut referenced = false;
        for bot in bots {
            if get_str(bot, "avatarUrl") != Some(url.as_str()) {
                continue;
            }
            if self.bot(bot) {
                return true;
            }
            referenced = true;
        }
        for thread_id in threads_referencing {
            if self.thread(thread_id, bots) {
                return true;
            }
            referenced = true;
        }
        !referenced
    }
}

/// `bot.threadId === threadId || Boolean(bot.tasks?.some((task) => task.threadId === threadId))`
/// (`server/thread-bot-index.ts:7-8`).
pub fn bot_owns_thread(bot: &Obj, thread_id: &str) -> bool {
    get_str(bot, "threadId") == Some(thread_id)
        || bot
            .get("tasks")
            .and_then(Value::as_array)
            .is_some_and(|tasks| {
                tasks
                    .iter()
                    .filter_map(Value::as_object)
                    .any(|task| get_str(task, "threadId") == Some(thread_id))
            })
}

/// `sectionContextKey` (`server/section-context.ts:41-43`).
fn section_key(section: Option<&str>) -> &str {
    section.map(trim).unwrap_or("")
}

/// Read-only port of `readSections()` (`server/section-context.ts:49-83`).
/// Never writes or creates files on disk; missing or invalid `section-contexts.json` returns `[]`.
pub fn read_sections(data_dir: &Path) -> Vec<String> {
    crate::section_context::read_sections(data_dir)
}

/// Per-member SSE tracking of which bots and rooms have been shown on this stream
/// (`StreamSeen`, `server/bot-visibility.ts:403-406`).
#[derive(Debug, Default, Clone)]
pub struct StreamSeen {
    pub bots: HashSet<String>,
    pub groups: HashSet<String>,
}

/// Context passed into `frame_for_member` (`FrameContext`, `server/bot-visibility.ts:408-413`,
/// `memberFrameContext`, `server/index.ts:1199-1212`).
pub struct FrameContext<'a> {
    pub visible: &'a VisibleSet,
    pub bots: &'a [Obj],
    pub fresh_bot: &'a mut dyn FnMut(&str) -> Option<Obj>,
}

/// Result of `frame_for_member`: dropped (`undefined`), passed through unchanged (caller reuses
/// shared frame), or replaced with a narrowed payload.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameOutcome {
    Dropped,
    Unchanged,
    Replaced(Value),
}

/// `memberFramePayload` (`server/bot-visibility.ts:490-493`): strips `vpsAlias` from `"bot"`
/// payloads before any audience narrowing, reusing the shared admin frame when unchanged.
pub fn member_frame_payload(payload: &Value) -> MemberPayload {
    let Some(obj) = payload.as_object() else {
        return MemberPayload::Same;
    };
    if get_str(obj, "kind") != Some("bot") {
        return MemberPayload::Same;
    }
    let Some(bot) = obj.get("bot").and_then(Value::as_object) else {
        return MemberPayload::Same;
    };
    if !bot.contains_key("vpsAlias") {
        return MemberPayload::Same;
    }
    let mut stripped_bot = bot.clone();
    stripped_bot.shift_remove("vpsAlias");
    let mut out = obj.clone();
    out.insert("bot".into(), Value::Object(stripped_bot));
    MemberPayload::Other(Value::Object(out))
}

/// `noteSeen` (`server/bot-visibility.ts:636-644`): keeps `seen` current while nothing is
/// restricted so restricting a bot later withdraws it with a single `bot.deleted`.
pub fn note_seen(payload: &Value, seen: &mut StreamSeen) {
    let Some(obj) = payload.as_object() else {
        return;
    };
    match get_str(obj, "kind").unwrap_or("") {
        "bot" => {
            if let Some(id) = obj
                .get("bot")
                .and_then(Value::as_object)
                .and_then(|bot| get_str(bot, "id"))
                .filter(|id| !id.is_empty())
            {
                seen.bots.insert(id.to_owned());
            }
        }
        "bot.deleted" => {
            if let Some(id) = get_str(obj, "botId") {
                seen.bots.remove(id);
            }
        }
        "group" => {
            if let Some(id) = obj
                .get("group")
                .and_then(Value::as_object)
                .and_then(|group| get_str(group, "id"))
                .filter(|id| !id.is_empty())
            {
                seen.groups.insert(id.to_owned());
            }
        }
        "group.deleted" => {
            if let Some(id) = get_str(obj, "groupId") {
                seen.groups.remove(id);
            }
        }
        _ => {}
    }
}

/// `routineVisible` (`server/bot-visibility.ts:653-658`) on a personal server (`groups == []`).
fn routine_visible(value: &Obj, visible: &VisibleSet, bots: &[Obj]) -> bool {
    if visible.everything() {
        return true;
    }
    if get_str(value, "groupId").is_some_and(|id| !id.is_empty()) {
        return false;
    }
    get_str(value, "botId").is_some_and(|id| visible.bot_id(id, bots))
}

/// `routineRunVisible` (`server/bot-visibility.ts:673-676`) on a personal server.
fn routine_run_visible(run: &Obj, visible: &VisibleSet, bots: &[Obj]) -> bool {
    if !routine_visible(run, visible, bots) {
        return false;
    }
    ["threadId", "resultsThreadId", "sourceThreadId"]
        .into_iter()
        .all(|key| {
            get_str(run, key)
                .filter(|id| !id.is_empty())
                .is_none_or(|id| !visible.hides(id, bots))
        })
}

/// `webhookVisible` (`server/bot-visibility.ts:647-651`) on a personal server (`groups == []`).
pub fn webhook_visible(value: &Obj, visible: &VisibleSet, bots: &[Obj]) -> bool {
    if visible.everything() {
        return true;
    }
    let Some(bot_id) = get_str(value, "botId") else {
        return false;
    };
    if !visible.bot_id(bot_id, bots) {
        return false;
    }
    get_str(value, "groupId").is_none_or(str::is_empty)
}

/// `frameForMember` (`server/bot-visibility.ts:528-633`) on a personal server (`groups == []`,
/// `filtersThreads == false`).
pub fn frame_for_member(
    payload: &Value,
    ctx: &mut FrameContext<'_>,
    seen: &mut StreamSeen,
) -> FrameOutcome {
    let Some(obj) = payload.as_object() else {
        return FrameOutcome::Unchanged;
    };
    let visible = ctx.visible;
    let bots = ctx.bots;
    let kind = get_str(obj, "kind").unwrap_or("");
    let field = |key: &str| obj.get(key).and_then(Value::as_object);

    match kind {
        "sections" => {
            let sections: Vec<String> = obj
                .get("sections")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let mut out = obj.clone();
            out.insert("sections".into(), json!(visible.sections(&sections, bots)));
            FrameOutcome::Replaced(Value::Object(out))
        }
        "bot.queued" => {
            let mut filtered = Obj::new();
            if let Some(queues) = field("queues") {
                for (thread_id, queue) in queues {
                    if visible.thread(thread_id, bots) {
                        filtered.insert(thread_id.clone(), queue.clone());
                    }
                }
            }
            let mut out = obj.clone();
            out.insert("queues".into(), Value::Object(filtered));
            FrameOutcome::Replaced(Value::Object(out))
        }
        "bots.order" => {
            let bot_ids: Vec<Value> = obj
                .get("botIds")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|id| visible.bot_id(id, bots))
                        .map(|id| json!(id))
                        .collect()
                })
                .unwrap_or_default();
            let mut out = obj.clone();
            out.insert("botIds".into(), Value::Array(bot_ids));
            FrameOutcome::Replaced(Value::Object(out))
        }
        "groups.order" => {
            let group_ids: Vec<Value> = if visible.everything() {
                obj.get("groupIds")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|id| json!(id))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut out = obj.clone();
            out.insert("groupIds".into(), Value::Array(group_ids));
            FrameOutcome::Replaced(Value::Object(out))
        }
        "message" | "message.patch" | "thread" => {
            let thread_id = get_str(obj, "threadId").unwrap_or("");
            if visible.thread(thread_id, bots) {
                FrameOutcome::Unchanged
            } else {
                FrameOutcome::Dropped
            }
        }
        "bot" => {
            let bot = field("bot").cloned().unwrap_or_default();
            let id = get_str(&bot, "id").unwrap_or("").to_owned();
            if !visible.bot_id(&id, bots) {
                if !seen.bots.remove(&id) {
                    return FrameOutcome::Dropped;
                }
                return FrameOutcome::Replaced(json!({ "kind": "bot.deleted", "botId": id }));
            }
            let next_bot = if !seen.bots.contains(&id) {
                seen.bots.insert(id.clone());
                if let Some(mut fresh) = (ctx.fresh_bot)(&id) {
                    assign(&mut fresh, &bot);
                    visible.member_bot(fresh)
                } else {
                    visible.member_bot(bot)
                }
            } else {
                visible.member_bot(bot)
            };
            let mut out = obj.clone();
            out.insert("bot".into(), Value::Object(next_bot));
            FrameOutcome::Replaced(Value::Object(out))
        }
        "bot.deleted" => {
            let id = get_str(obj, "botId").unwrap_or("");
            if seen.bots.remove(id) {
                FrameOutcome::Unchanged
            } else {
                FrameOutcome::Dropped
            }
        }
        "group" => {
            let group = field("group");
            let id = group
                .and_then(|g| get_str(g, "id"))
                .unwrap_or("")
                .to_owned();
            if !visible.everything() {
                if !seen.groups.remove(&id) {
                    return FrameOutcome::Dropped;
                }
                return FrameOutcome::Replaced(json!({ "kind": "group.deleted", "groupId": id }));
            }
            if !seen.groups.contains(&id) {
                seen.groups.insert(id);
            }
            if visible.is_member()
                && let Some(group) = group
                && group.contains_key("audienceFloor")
            {
                let mut stripped = group.clone();
                stripped.shift_remove("audienceFloor");
                let mut out = obj.clone();
                out.insert("group".into(), Value::Object(stripped));
                return FrameOutcome::Replaced(Value::Object(out));
            }
            FrameOutcome::Unchanged
        }
        "group.deleted" => {
            let id = get_str(obj, "groupId").unwrap_or("");
            if seen.groups.remove(id) {
                FrameOutcome::Unchanged
            } else {
                FrameOutcome::Dropped
            }
        }
        "notify" => {
            let Some(notification) = field("notification") else {
                return FrameOutcome::Dropped;
            };
            let thread_id = get_str(notification, "threadId").unwrap_or("");
            let bot_ok = !truthy(get(notification, "botId"))
                || visible.bot_id(get_str(notification, "botId").unwrap_or(""), bots);
            if visible.thread(thread_id, bots) && bot_ok {
                FrameOutcome::Unchanged
            } else {
                FrameOutcome::Dropped
            }
        }
        "routine" => match field("routine") {
            Some(routine) if routine_visible(routine, visible, bots) => FrameOutcome::Unchanged,
            _ => FrameOutcome::Dropped,
        },
        "routine.run" => match field("run") {
            Some(run) if routine_run_visible(run, visible, bots) => FrameOutcome::Unchanged,
            _ => FrameOutcome::Dropped,
        },
        "webhook" => match field("webhook") {
            Some(webhook) if webhook_visible(webhook, visible, bots) => FrameOutcome::Unchanged,
            _ => FrameOutcome::Dropped,
        },
        "webhook.attempt" => FrameOutcome::Dropped,
        "runtime" => {
            let thread_id = field("event")
                .and_then(|ev| get_str(ev, "threadId"))
                .unwrap_or("");
            if visible.thread(thread_id, bots) {
                FrameOutcome::Unchanged
            } else {
                FrameOutcome::Dropped
            }
        }
        "screen" => {
            let bot_id = get_str(obj, "botId").unwrap_or("");
            let thread_id = get_str(obj, "threadId").unwrap_or("");
            if visible.bot_id(bot_id, bots) && visible.thread(thread_id, bots) {
                FrameOutcome::Unchanged
            } else {
                FrameOutcome::Dropped
            }
        }
        "computer" => {
            let bot_id = get_str(obj, "botId").unwrap_or("");
            if visible.bot_id(bot_id, bots) {
                FrameOutcome::Unchanged
            } else {
                FrameOutcome::Dropped
            }
        }
        "computer-control" => {
            let bot_id = get_str(obj, "botId").unwrap_or("");
            if !visible.bot_id(bot_id, bots) {
                return FrameOutcome::Dropped;
            }
            if let Some(help) = field("help")
                && let Some(thread_id) = get_str(help, "threadId")
                && visible.hides(thread_id, bots)
            {
                let mut out = obj.clone();
                out.shift_remove("help");
                out.insert("helpReason".into(), Value::Null);
                return FrameOutcome::Replaced(Value::Object(out));
            }
            FrameOutcome::Unchanged
        }
        "config" | "routine.deleted" | "webhook.deleted" => FrameOutcome::Unchanged,
        _ => {
            if let Some(thread_id) = get_str(obj, "threadId")
                && !visible.thread(thread_id, bots)
            {
                return FrameOutcome::Dropped;
            }
            if let Some(bot_id) = get_str(obj, "botId")
                && !visible.bot_id(bot_id, bots)
            {
                return FrameOutcome::Dropped;
            }
            if get_str(obj, "groupId").is_some() && !visible.everything() {
                return FrameOutcome::Dropped;
            }
            FrameOutcome::Unchanged
        }
    }
}

/// Store-side [`FrameLookup`] adapter avoiding lock re-entry while `Store` broadcasts or subscribes.
pub enum StoreFilterCtx<'a> {
    ReadOnly(&'a [Obj]),
    WithFreshBot {
        bots: &'a [Obj],
        fresh_bot: Option<(String, Obj)>,
    },
    MutableStore(&'a mut Store),
}

impl FrameLookup for StoreFilterCtx<'_> {
    fn bots(&self) -> &[Obj] {
        match self {
            Self::ReadOnly(bots) | Self::WithFreshBot { bots, .. } => bots,
            Self::MutableStore(store) => &store.bots,
        }
    }

    fn fresh_bot(&mut self, bot_id: &str) -> Option<Obj> {
        match self {
            Self::ReadOnly(_) => None,
            Self::WithFreshBot { fresh_bot, .. } => fresh_bot
                .as_ref()
                .filter(|(id, _)| id == bot_id)
                .map(|(_, bot)| bot.clone()),
            Self::MutableStore(store) => store
                .public_bot(bot_id)
                .ok()
                .and_then(|value| value.as_object().cloned()),
        }
    }
}

/// Per-member SSE filter wired into `EventHub` (`streamView` + `memberFrame`,
/// `server/index.ts:4701-4723`).
pub struct MemberStreamFilter {
    viewer: Viewer,
    seen: StreamSeen,
}

impl MemberStreamFilter {
    /// Initializes `seen.bots` with every bot currently visible to `viewer` (`streamView`,
    /// `server/index.ts:4701`).
    pub fn new(viewer: Viewer, bots: &[Obj]) -> Self {
        let visible_now = VisibleSet::new(bots, viewer.clone());
        let seen_bots = bots
            .iter()
            .filter(|bot| visible_now.bot(bot))
            .filter_map(|bot| get_str(bot, "id").map(str::to_owned))
            .collect();
        Self {
            viewer,
            seen: StreamSeen {
                bots: seen_bots,
                groups: HashSet::new(),
            },
        }
    }
}

impl FrameFilter for MemberStreamFilter {
    fn filter(
        &mut self,
        lookup: &mut dyn FrameLookup,
        stream_id: &str,
        seq: u64,
        payload: &Value,
        default_frame: Option<&Arc<str>>,
    ) -> Option<Arc<str>> {
        // `adminOnly` frames (`clientFrame === null`) never reach members (`server/index.ts:4715`).
        let default_frame = default_frame?;
        let visible = VisibleSet::new(lookup.bots(), self.viewer.clone());
        if !visible.is_member() {
            return Some(Arc::clone(default_frame));
        }
        if visible.everything() {
            note_seen(payload, &mut self.seen);
            return Some(Arc::clone(default_frame));
        }
        // `frame_for_member` calls `fresh_bot` only when a newly visible `"bot"` frame arrives;
        // fetch it up front so `lookup.bots()` can stay borrowed directly with zero roster copy.
        let mut prefetched_fresh = match payload.as_object() {
            Some(obj) if get_str(obj, "kind") == Some("bot") => {
                let id = obj
                    .get("bot")
                    .and_then(Value::as_object)
                    .and_then(|bot| get_str(bot, "id"))
                    .unwrap_or("");
                if visible.bot_id(id, lookup.bots()) && !self.seen.bots.contains(id) {
                    lookup.fresh_bot(id)
                } else {
                    None
                }
            }
            _ => None,
        };
        let bots = lookup.bots();
        let mut fresh = |_: &str| prefetched_fresh.take();
        let mut ctx = FrameContext {
            visible: &visible,
            bots,
            fresh_bot: &mut fresh,
        };
        match frame_for_member(payload, &mut ctx, &mut self.seen) {
            FrameOutcome::Dropped => None,
            FrameOutcome::Unchanged => Some(Arc::clone(default_frame)),
            FrameOutcome::Replaced(narrowed) => Some(event_frame(stream_id, seq, &narrowed).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::obj;
    use serde_json::json;

    #[test]
    fn stored_visibility_normalizes_and_fails_closed() {
        assert_eq!(stored_visibility(None), BotVisibility::Everyone);
        assert_eq!(
            stored_visibility(Some(&Value::Null)),
            BotVisibility::Everyone
        );
        assert_eq!(
            stored_visibility(Some(&json!("everyone"))),
            BotVisibility::Everyone
        );
        assert_eq!(
            stored_visibility(Some(&json!("admins"))),
            BotVisibility::Admins
        );
        assert_eq!(
            stored_visibility(Some(&json!({ "people": [] }))),
            BotVisibility::Admins
        );
        assert_eq!(
            stored_visibility(Some(&json!({ "people": ["   "] }))),
            BotVisibility::Admins
        );
        assert_eq!(
            stored_visibility(Some(
                &json!({ "people": [" Alice@Example.COM ", "@Corp.Test", "alice@example.com"] })
            )),
            BotVisibility::People(vec![
                "alice@example.com".to_owned(),
                "@corp.test".to_owned(),
            ])
        );
        // Unrecognised or invalid values — including `{"$undefined": true}` and objects with
        // extra keys holding `{"$undefined": true}` — fail closed to `Admins`.
        for bad in [
            json!({ "$undefined": true }),
            json!({ "$undefined": false }),
            json!({ "$undefined": true, "extra": 1 }),
            json!({ "people": ["alice@example.test"], "extra": { "$undefined": true } }),
            json!({ "people": ["alice@example.test", { "$undefined": true }] }),
            json!({}),
            json!("unknown"),
            json!(""),
            json!(true),
            json!(false),
            json!(42),
            json!([]),
            json!({ "people": ["not-an-email"] }),
            json!({ "people": ["alice@example.com"], "extra": 1 }),
            json!({ "people": [123] }),
            json!({ "people": ["@.bad"] }),
            json!({ "people": ["a@b"] }),
            json!({ "people": [format!("{}@example.com", "a".repeat(310))] }),
            json!({ "people": vec!["a@b.co"; MAX_VISIBILITY_PEOPLE + 1] }),
        ] {
            assert_eq!(
                stored_visibility(Some(&bad)),
                BotVisibility::Admins,
                "{bad}"
            );
            assert!(is_restricted(Some(&bad)), "{bad}");
        }
    }

    #[test]
    fn visible_set_uses_actual_stored_field_presence_and_type() {
        let missing_bot = obj(json!({
            "id": "b-missing",
            "name": "Missing",
            "section": "PublicDept",
        }));
        let null_bot = obj(json!({
            "id": "b-null",
            "name": "NullVis",
            "visibility": null,
            "section": "PublicDept",
        }));
        let everyone_bot = obj(json!({
            "id": "b-everyone",
            "name": "Everyone",
            "visibility": "everyone",
            "vpsAlias": "pub-box",
            "section": "PublicDept",
        }));
        let admins_bot = obj(json!({
            "id": "b-admins",
            "name": "Admins",
            "visibility": "admins",
            "section": "AdminDept",
        }));
        let people_bot = obj(json!({
            "id": "b-people",
            "name": "People",
            "visibility": { "people": ["Alice@Example.Test", "@corp.test"] },
            "section": "PeopleDept",
        }));
        let dollar_undefined_bot = obj(json!({
            "id": "b-dollar-undef",
            "name": "DollarUndef",
            "visibility": { "$undefined": true },
            "section": "SentinelDept",
        }));
        let nested_extra_bot = obj(json!({
            "id": "b-nested-extra",
            "name": "NestedExtra",
            "visibility": { "people": ["alice@example.test"], "extra": { "$undefined": true } },
            "section": "NestedDept",
        }));
        let nested_item_bot = obj(json!({
            "id": "b-nested-item",
            "name": "NestedItem",
            "visibility": { "people": ["alice@example.test", { "$undefined": true }] },
            "section": "NestedDept",
        }));

        // StoredVisibility preserves exact field presence and raw JSON type.
        assert_eq!(
            StoredVisibility::from_bot(&missing_bot),
            StoredVisibility::Missing
        );
        assert_eq!(
            StoredVisibility::from_bot(&null_bot),
            StoredVisibility::Present(Value::Null)
        );
        assert_eq!(
            StoredVisibility::from_bot(&everyone_bot),
            StoredVisibility::Present(json!("everyone"))
        );
        assert_eq!(
            StoredVisibility::from_bot(&admins_bot),
            StoredVisibility::Present(json!("admins"))
        );
        assert_eq!(
            StoredVisibility::from_bot(&dollar_undefined_bot),
            StoredVisibility::Present(json!({ "$undefined": true }))
        );
        assert_eq!(
            StoredVisibility::from_bot(&dollar_undefined_bot).effective(),
            BotVisibility::Admins
        );
        assert!(StoredVisibility::from_bot(&dollar_undefined_bot).is_restricted());
        assert_eq!(
            StoredVisibility::from_bot(&nested_extra_bot).effective(),
            BotVisibility::Admins
        );
        assert_eq!(
            StoredVisibility::from_bot(&nested_item_bot).effective(),
            BotVisibility::Admins
        );

        // 1) Roster with only missing / null / everyone is unrestricted for members.
        let open_roster = vec![missing_bot.clone(), null_bot.clone(), everyone_bot.clone()];
        let open_member = VisibleSet::new(&open_roster, Viewer::Member { email: None });
        assert!(open_member.everything());
        assert!(open_member.bot(&missing_bot));
        assert!(open_member.bot(&null_bot));
        assert!(open_member.bot(&everyone_bot));

        // 2) Adding ONLY a `{"$undefined": true}` bot flips `everything` to false and hides it.
        let sentinel_roster = vec![everyone_bot.clone(), dollar_undefined_bot.clone()];
        let anon_sentinel = VisibleSet::new(&sentinel_roster, Viewer::Member { email: None });
        assert!(!anon_sentinel.everything());
        assert!(anon_sentinel.bot(&everyone_bot));
        assert!(!anon_sentinel.bot(&dollar_undefined_bot));
        let narrowed = anon_sentinel.member_bot(everyone_bot.clone());
        assert!(!narrowed.contains_key("visibility"));
        assert!(!narrowed.contains_key("vpsAlias"));
        assert_eq!(
            anon_sentinel.sections(
                &["PublicDept".to_owned(), "SentinelDept".to_owned()],
                &sentinel_roster,
            ),
            vec!["PublicDept".to_owned()]
        );

        // 3) Full mixed roster: Alice sees missing/null/everyone/valid-people, NEVER admins or
        //    any unsupported object (including `{"$undefined": true}` and nested extra/item forms).
        let mixed_roster = vec![
            missing_bot.clone(),
            null_bot.clone(),
            everyone_bot.clone(),
            admins_bot.clone(),
            people_bot.clone(),
            dollar_undefined_bot.clone(),
            nested_extra_bot.clone(),
            nested_item_bot.clone(),
        ];
        let alice = VisibleSet::new(
            &mixed_roster,
            Viewer::Member {
                email: Some("alice@example.test".to_owned()),
            },
        );
        assert!(!alice.everything());
        assert!(alice.bot(&missing_bot));
        assert!(alice.bot(&null_bot));
        assert!(alice.bot(&everyone_bot));
        assert!(alice.bot(&people_bot));
        assert!(!alice.bot(&admins_bot));
        assert!(!alice.bot(&dollar_undefined_bot));
        assert!(!alice.bot(&nested_extra_bot));
        assert!(!alice.bot(&nested_item_bot));

        // 4) Admin (`Viewer::All`) still sees every bot and retains raw `visibility`.
        let admin = VisibleSet::new(&mixed_roster, Viewer::All);
        assert!(admin.everything());
        for bot in &mixed_roster {
            assert!(admin.bot(bot));
        }
        let admin_copy = admin.member_bot(dollar_undefined_bot.clone());
        assert_eq!(
            admin_copy.get("visibility"),
            Some(&json!({ "$undefined": true }))
        );
    }

    #[test]
    fn viewer_sees_matches_admin_and_member_audiences() {
        let everyone = json!("everyone");
        let admins = json!("admins");
        let people = json!({ "people": ["alice@example.test", "@corp.test"] });
        let corrupt = json!({ "people": ["bad"] });

        assert!(viewer_sees(&Viewer::All, Some(&admins)));
        assert!(viewer_sees(&Viewer::All, Some(&people)));
        assert!(viewer_sees(&Viewer::All, Some(&corrupt)));

        let anon_member = Viewer::Member { email: None };
        assert!(viewer_sees(&anon_member, None));
        assert!(viewer_sees(&anon_member, Some(&everyone)));
        assert!(!viewer_sees(&anon_member, Some(&admins)));
        assert!(!viewer_sees(&anon_member, Some(&people)));
        assert!(!viewer_sees(&anon_member, Some(&corrupt)));

        let alice = Viewer::Member {
            email: Some("  ALICE@Example.Test ".to_owned()),
        };
        assert!(viewer_sees(&alice, Some(&people)));
        assert!(!viewer_sees(&alice, Some(&admins)));

        let corp = Viewer::Member {
            email: Some("bob@corp.test".to_owned()),
        };
        assert!(viewer_sees(&corp, Some(&people)));

        let bare_domain = Viewer::Member {
            email: Some("@corp.test".to_owned()),
        };
        assert!(!viewer_sees(&bare_domain, Some(&people)));

        let outsider = Viewer::Member {
            email: Some("eve@other.test".to_owned()),
        };
        assert!(!viewer_sees(&outsider, Some(&people)));
    }

    #[test]
    fn visible_set_narrows_bots_and_sections_matching_original() {
        let public_bot = obj(json!({
            "id": "b1",
            "name": "Public",
            "visibility": "everyone",
            "vpsAlias": "box-a",
            "section": "SharedDept",
        }));
        let admin_bot = obj(json!({
            "id": "b2",
            "name": "Secret",
            "visibility": "admins",
            "vpsAlias": "box-b",
            "section": "AdminDept",
        }));
        let all_sections = vec![
            "SharedDept".to_owned(),
            "AdminDept".to_owned(),
            "UnusedDept".to_owned(),
        ];

        // 1) Unrestricted roster: member gets `everything == true`, strips only `vpsAlias`, keeps
        //    `"visibility": "everyone"` and all sections.
        let unrestricted = vec![public_bot.clone()];
        let member_unrestricted = VisibleSet::new(&unrestricted, Viewer::Member { email: None });
        assert!(member_unrestricted.everything());
        assert!(member_unrestricted.bot(&public_bot));
        let narrowed = member_unrestricted.member_bot(public_bot.clone());
        assert_eq!(narrowed.get("visibility"), Some(&json!("everyone")));
        assert!(!narrowed.contains_key("vpsAlias"));
        assert_eq!(
            member_unrestricted.sections(&all_sections, &unrestricted),
            all_sections
        );

        // 2) Restricted roster: admin still sees everything untouched; member hides `admin_bot`,
        //    strips BOTH `visibility` and `vpsAlias`, and filters sections to visible bots only.
        let restricted = vec![public_bot.clone(), admin_bot.clone()];
        let admin_set = VisibleSet::new(&restricted, Viewer::All);
        assert!(admin_set.everything());
        assert!(admin_set.bot(&admin_bot));
        let admin_copy = admin_set.member_bot(admin_bot.clone());
        assert_eq!(admin_copy.get("visibility"), Some(&json!("admins")));
        assert_eq!(admin_copy.get("vpsAlias"), Some(&json!("box-b")));
        assert_eq!(admin_set.sections(&all_sections, &restricted), all_sections);

        let member_restricted = VisibleSet::new(&restricted, Viewer::Member { email: None });
        assert!(!member_restricted.everything());
        assert!(member_restricted.bot(&public_bot));
        assert!(!member_restricted.bot(&admin_bot));
        let member_copy = member_restricted.member_bot(public_bot.clone());
        assert!(!member_copy.contains_key("visibility"));
        assert!(!member_copy.contains_key("vpsAlias"));
        assert_eq!(
            member_restricted.sections(&all_sections, &restricted),
            vec!["SharedDept".to_owned()]
        );
    }

    #[test]
    fn read_sections_is_read_only_and_matches_schema_rules() {
        let dir = std::env::temp_dir().join(format!("orb-vis-sections-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_sections(&dir).is_empty());

        let file = dir.join("section-contexts.json");
        std::fs::write(
            &file,
            serde_json::to_string(&json!({
                "version": 1,
                "sections": [" Engineering ", "", "Ops", "Engineering"],
                "contexts": {
                    "Design": { "text": "Brief", "updatedAt": 1700000000000.0 },
                    "Oversized": { "text": "x".repeat(SECTION_CONTEXT_MAX_BYTES + 1), "updatedAt": 1700000000000.0 }
                },
                "memoryKeys": { "Engineering": "team:1" }
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            read_sections(&dir),
            vec![
                "Engineering".to_owned(),
                "Ops".to_owned(),
                "Design".to_owned()
            ]
        );

        // Invalid schema fails closed to `[]` without touching disk.
        std::fs::write(&file, r#"{"version":2,"sections":["Bad"],"contexts":{}}"#).unwrap();
        assert!(read_sections(&dir).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_sections_follows_two_pass_js_key_order_without_sorting_non_indices() {
        let dir =
            std::env::temp_dir().join(format!("orb-vis-sections-order-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("section-contexts.json");

        // 1) Non-numeric names preserve input order (must NOT be sorted alphabetically).
        std::fs::write(
            &file,
            r#"{"version":1,"contexts":{"Beta":{"text":"m","updatedAt":5},"Alpha":{"text":"m","updatedAt":5}}}"#,
        )
        .unwrap();
        assert_eq!(
            read_sections(&dir),
            vec!["Beta".to_owned(), "Alpha".to_owned()]
        );

        // 2) Numeric array indices precede non-numeric names in ascending numeric order.
        std::fs::write(
            &file,
            r#"{"version":1,"contexts":{"10":{"text":"m","updatedAt":5},"2":{"text":"m","updatedAt":5},"Alpha":{"text":"m","updatedAt":5},"4294967295":{"text":"m","updatedAt":5},"4294967294":{"text":"m","updatedAt":5},"01":{"text":"m","updatedAt":5},"0":{"text":"m","updatedAt":5},"-1":{"text":"m","updatedAt":5}}}"#,
        )
        .unwrap();
        assert_eq!(
            read_sections(&dir),
            vec![
                "0".to_owned(),
                "2".to_owned(),
                "10".to_owned(),
                "4294967294".to_owned(),
                "Alpha".to_owned(),
                "4294967295".to_owned(),
                "01".to_owned(),
                "-1".to_owned(),
            ]
        );

        // 3) Names that become array indices after trimming (`" 2"`, `"1 "`) are reordered by the
        //    second `Object.keys(contexts)` pass, while non-index names keep insertion order.
        std::fs::write(
            &file,
            r#"{"version":1,"contexts":{"Alpha":{"text":"m","updatedAt":5}," 2":{"text":"m","updatedAt":5},"1 ":{"text":"m","updatedAt":5},"Beta":{"text":"m","updatedAt":5}}}"#,
        )
        .unwrap();
        assert_eq!(
            read_sections(&dir),
            vec![
                "1".to_owned(),
                "2".to_owned(),
                "Alpha".to_owned(),
                "Beta".to_owned(),
            ]
        );

        // 4) Trimming duplicates + Pass-1 order + explicit `sections` array mixed with `contexts`:
        //    explicit `sections` keep array order first, then deduplicated `Object.keys(contexts)`
        //    follow; non-index overwrite (`" 01 "` then `"01"`) keeps first-insertion slot before
        //    `"Gamma"`, and `" 10 "` / `"10"` collapse into one `"10"` before non-indices.
        let oversized = "x".repeat(SECTION_CONTEXT_MAX_BYTES + 1);
        std::fs::write(
            &file,
            format!(
                r#"{{"version":1,"sections":[" Zeta ","10","Beta","10",""],"contexts":{{" 01 ":{{"text":"m","updatedAt":5}},"Gamma":{{"text":"m","updatedAt":5}},"01":{{"text":"m","updatedAt":5}}," 2 ":{{"text":"m","updatedAt":5}},"2":{{"text":"{oversized}","updatedAt":5}},"1 ":{{"text":"m","updatedAt":5}}," 10 ":{{"text":"m","updatedAt":5}},"Beta ":{{"text":"m","updatedAt":5}}}}}}"#
            ),
        )
        .unwrap();
        assert_eq!(
            read_sections(&dir),
            vec![
                "Zeta".to_owned(),
                "10".to_owned(),
                "Beta".to_owned(),
                "1".to_owned(),
                "2".to_owned(),
                "01".to_owned(),
                "Gamma".to_owned(),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thread_visibility_hides_and_subject_visible_match_personal_server_rules() {
        let pub_bot = obj(json!({
            "id": "pub",
            "threadId": "t-pub-main",
            "tasks": [{ "threadId": "t-pub-main" }, { "threadId": "t-pub-side" }],
            "visibility": "everyone",
        }));
        let hidden_bot = obj(json!({
            "id": "adm",
            "threadId": "t-adm-main",
            "tasks": [{ "threadId": "t-adm-main" }, { "threadId": "t-adm-side" }],
            "visibility": "admins",
        }));
        let marker_bot = obj(json!({
            "id": "marker",
            "threadId": "t-marker",
            "visibility": { "$undefined": true },
        }));
        let people_bot = obj(json!({
            "id": "hr",
            "threadId": "t-hr",
            "tasks": [{ "threadId": "t-hr" }],
            "visibility": { "people": ["ada@example.test"] },
        }));
        let bots = vec![pub_bot, hidden_bot, marker_bot, people_bot];

        let admin = VisibleSet::new(&bots, Viewer::All);
        for tid in [
            "t-pub-main",
            "t-pub-side",
            "t-adm-main",
            "t-adm-side",
            "t-marker",
            "t-hr",
            "t-orphan",
        ] {
            assert!(admin.thread(tid, &bots), "admin thread {tid}");
            assert!(!admin.hides(tid, &bots), "admin hides {tid}");
            assert!(
                admin.thread_subject_visible(tid, &bots),
                "admin subject {tid}"
            );
        }

        let anon = VisibleSet::new(&bots, Viewer::Member { email: None });
        assert!(!anon.everything());
        assert!(anon.thread("t-pub-main", &bots));
        assert!(anon.thread("t-pub-side", &bots));
        assert!(!anon.hides("t-pub-main", &bots));
        assert!(!anon.hides("t-pub-side", &bots));
        for hidden in ["t-adm-main", "t-adm-side", "t-marker", "t-hr"] {
            assert!(!anon.thread(hidden, &bots), "anon thread {hidden}");
            assert!(anon.hides(hidden, &bots), "anon hides {hidden}");
            assert!(
                !anon.thread_subject_visible(hidden, &bots),
                "anon subject {hidden}"
            );
        }
        // Orphan/unknown thread: `thread` is false for a member, while `hides` is false on a
        // personal server (so `subjectVisible` passes to the route's 404, and `threadShown` does
        // not drop orphaned rows).
        assert!(!anon.thread("t-orphan", &bots));
        assert!(!anon.hides("t-orphan", &bots));
        assert!(anon.thread_subject_visible("t-orphan", &bots));

        let ada = VisibleSet::new(
            &bots,
            Viewer::Member {
                email: Some("ada@example.test".to_owned()),
            },
        );
        assert!(ada.thread("t-hr", &bots));
        assert!(!ada.hides("t-hr", &bots));
        assert!(!ada.thread("t-adm-side", &bots));
        assert!(ada.hides("t-adm-side", &bots));
        assert!(!ada.thread("t-marker", &bots));
        assert!(ada.hides("t-marker", &bots));
    }

    #[test]
    fn frame_for_member_filters_hidden_frames_narrows_lists_and_handles_visibility_transitions() {
        let pub_bot = obj(json!({
            "id": "pub",
            "threadId": "t-pub",
            "section": "Ops",
            "visibility": "everyone",
            "vpsAlias": "alpha-vps",
            "tasks": [{ "threadId": "t-pub" }, { "threadId": "t-pub-2" }],
        }));
        let hr_bot = obj(json!({
            "id": "hr",
            "threadId": "t-hr",
            "section": "People",
            "visibility": { "people": ["ada@example.test"] },
            "tasks": [{ "threadId": "t-hr" }],
        }));
        let adm_bot = obj(json!({
            "id": "adm",
            "threadId": "t-adm",
            "section": "People",
            "visibility": "admins",
            "tasks": [{ "threadId": "t-adm" }],
        }));
        let corp_bot = obj(json!({
            "id": "corp",
            "threadId": "t-corp",
            "visibility": { "people": ["@example.test"] },
            "tasks": [{ "threadId": "t-corp" }],
        }));
        let bots = vec![pub_bot.clone(), hr_bot, adm_bot, corp_bot];
        let bob_viewer = Viewer::Member {
            email: Some("bob@example.test".to_owned()),
        };
        let bob = VisibleSet::new(&bots, bob_viewer.clone());
        let mk_seen = || StreamSeen {
            bots: HashSet::from(["pub".to_owned(), "corp".to_owned()]),
            groups: HashSet::new(),
        };

        // 1) Hidden frames are dropped completely.
        for hidden in [
            json!({ "kind": "message", "threadId": "t-hr", "message": { "id": "x" } }),
            json!({ "kind": "message.patch", "threadId": "t-adm", "message": { "id": "x" } }),
            json!({ "kind": "thread", "threadId": "t-hr", "activeLeafId": "x" }),
            json!({ "kind": "bot", "bot": { "id": "hr" } }),
            json!({ "kind": "bot.deleted", "botId": "hr" }),
            json!({ "kind": "notify", "notification": { "botId": "hr", "threadId": "t-hr" } }),
            json!({ "kind": "runtime", "event": { "type": "content.delta", "threadId": "t-hr" } }),
            json!({ "kind": "screen", "botId": "hr", "threadId": "t-hr", "png": "..." }),
            json!({ "kind": "computer", "botId": "adm", "state": "waking" }),
            json!({ "kind": "computer-control", "botId": "adm", "held": true }),
            json!({ "kind": "notifications.read", "threadId": "t-hr", "ids": ["n1"] }),
            json!({ "kind": "future-kind", "threadId": "t-hr" }),
        ] {
            let mut fresh = |_: &str| None;
            let mut ctx = FrameContext {
                visible: &bob,
                bots: &bots,
                fresh_bot: &mut fresh,
            };
            assert_eq!(
                frame_for_member(&hidden, &mut ctx, &mut mk_seen()),
                FrameOutcome::Dropped,
                "{hidden}"
            );
        }

        // 2) Visible frames pass untouched and list/bot frames narrow cleanly.
        {
            let mut fresh = |_: &str| None;
            let mut ctx = FrameContext {
                visible: &bob,
                bots: &bots,
                fresh_bot: &mut fresh,
            };
            assert_eq!(
                frame_for_member(
                    &json!({ "kind": "message", "threadId": "t-pub-2", "message": { "id": "x" } }),
                    &mut ctx,
                    &mut mk_seen(),
                ),
                FrameOutcome::Unchanged
            );
            assert_eq!(
                frame_for_member(
                    &json!({ "kind": "sections", "sections": ["Ops", "People"] }),
                    &mut ctx,
                    &mut mk_seen(),
                ),
                FrameOutcome::Replaced(json!({ "kind": "sections", "sections": ["Ops"] }))
            );
            assert_eq!(
                frame_for_member(
                    &json!({ "kind": "bot.queued", "queues": { "t-pub": [1], "t-hr": [2] } }),
                    &mut ctx,
                    &mut mk_seen(),
                ),
                FrameOutcome::Replaced(json!({ "kind": "bot.queued", "queues": { "t-pub": [1] } }))
            );
            assert_eq!(
                frame_for_member(
                    &json!({ "kind": "bots.order", "botIds": ["hr", "pub", "corp"] }),
                    &mut ctx,
                    &mut mk_seen(),
                ),
                FrameOutcome::Replaced(json!({ "kind": "bots.order", "botIds": ["pub", "corp"] }))
            );
            assert_eq!(
                frame_for_member(
                    &json!({ "kind": "bot", "bot": { "id": "corp", "visibility": { "people": ["@example.test"] }, "vpsAlias": "box" } }),
                    &mut ctx,
                    &mut mk_seen(),
                ),
                FrameOutcome::Replaced(json!({ "kind": "bot", "bot": { "id": "corp" } }))
            );
        }

        // 3) Visible -> hidden withdraws ONCE as `bot.deleted`, then silent; hidden -> visible merges `freshBot`.
        let mut state = mk_seen();
        let mut restricted_bots = bots.clone();
        restricted_bots[0].insert("visibility".into(), json!("admins"));
        let after = VisibleSet::new(&restricted_bots, bob_viewer);
        {
            let mut fresh = |_: &str| None;
            let mut ctx = FrameContext {
                visible: &after,
                bots: &restricted_bots,
                fresh_bot: &mut fresh,
            };
            assert_eq!(
                frame_for_member(
                    &json!({ "kind": "bot", "bot": { "id": "pub" } }),
                    &mut ctx,
                    &mut state,
                ),
                FrameOutcome::Replaced(json!({ "kind": "bot.deleted", "botId": "pub" }))
            );
            assert_eq!(
                frame_for_member(
                    &json!({ "kind": "bot", "bot": { "id": "pub" } }),
                    &mut ctx,
                    &mut state,
                ),
                FrameOutcome::Dropped
            );
        }
        {
            let mut fresh = |id: &str| {
                Some(obj(json!({
                    "id": id,
                    "messages": [{ "id": "m1" }],
                    "visibility": "everyone",
                    "vpsAlias": "alpha-vps",
                })))
            };
            let mut ctx = FrameContext {
                visible: &bob,
                bots: &bots,
                fresh_bot: &mut fresh,
            };
            assert_eq!(
                frame_for_member(
                    &json!({ "kind": "bot", "bot": { "id": "pub", "name": "Pub" } }),
                    &mut ctx,
                    &mut state,
                ),
                FrameOutcome::Replaced(json!({
                    "kind": "bot",
                    "bot": { "id": "pub", "messages": [{ "id": "m1" }], "name": "Pub" }
                }))
            );
            assert!(state.bots.contains("pub"));
        }

        // 4) `member_frame_payload` strips only `vpsAlias` on `"bot"` frames and reuses unchanged frames.
        match member_frame_payload(&json!({ "kind": "bot", "bot": pub_bot })) {
            MemberPayload::Other(stripped) => {
                assert!(stripped["bot"].get("vpsAlias").is_none());
                assert_eq!(stripped["bot"]["visibility"], json!("everyone"));
            }
            _ => panic!("expected stripped member payload"),
        }
        assert!(matches!(
            member_frame_payload(&json!({ "kind": "bot", "bot": { "id": "pub" } })),
            MemberPayload::Same
        ));

        // 5) `note_seen` tracks bots added/deleted while unrestricted.
        let mut open_seen = StreamSeen::default();
        note_seen(
            &json!({ "kind": "bot", "bot": { "id": "new" } }),
            &mut open_seen,
        );
        assert!(open_seen.bots.contains("new"));
        note_seen(
            &json!({ "kind": "bot.deleted", "botId": "new" }),
            &mut open_seen,
        );
        assert!(!open_seen.bots.contains("new"));
    }

    #[tokio::test]
    async fn member_stream_filter_fails_closed_without_lookup_and_prefetches_fresh_bot_only_once() {
        use futures_util::{FutureExt, StreamExt};
        use openmausbot_runtime::hub::{ClientOptions, Event, EventHub, EventStream};
        use std::time::Duration;

        fn drain(stream: &mut EventStream) -> Vec<String> {
            let mut out = Vec::new();
            while let Some(Some(frame)) = tokio::task::unconstrained(stream.next()).now_or_never() {
                out.push(frame.to_string());
            }
            out
        }

        struct CountingLookup {
            bots: Vec<Obj>,
            fresh: Option<(String, Obj)>,
            fresh_calls: usize,
        }

        impl FrameLookup for CountingLookup {
            fn bots(&self) -> &[Obj] {
                &self.bots
            }
            fn fresh_bot(&mut self, bot_id: &str) -> Option<Obj> {
                self.fresh_calls += 1;
                self.fresh
                    .as_ref()
                    .filter(|(id, _)| id == bot_id)
                    .map(|(_, bot)| bot.clone())
            }
        }

        let pub_bot = obj(json!({
            "id": "pub",
            "threadId": "t-pub",
            "visibility": "everyone",
            "vpsAlias": "pub-box",
            "tasks": [{ "threadId": "t-pub" }],
        }));
        let secret_bot = obj(json!({
            "id": "sec",
            "threadId": "t-sec",
            "visibility": "admins",
            "vpsAlias": "sec-box",
            "tasks": [{ "threadId": "t-sec" }],
        }));
        let stay_admin_bot = obj(json!({
            "id": "adm-only",
            "threadId": "t-adm-only",
            "visibility": "admins",
            "tasks": [{ "threadId": "t-adm-only" }],
        }));
        let roster = vec![pub_bot.clone(), secret_bot.clone(), stay_admin_bot];
        let viewer = Viewer::Member { email: None };

        let hub = EventHub::new("s", Duration::from_secs(60));
        let mut admin = hub.subscribe(None, None, ClientOptions::default());
        let mut init_ctx = StoreFilterCtx::ReadOnly(&roster);
        let mut member = hub.subscribe_with(
            None,
            None,
            ClientOptions {
                admin: false,
                member_viewer: true,
                filter: Some(Box::new(MemberStreamFilter::new(viewer.clone(), &roster))),
                ..Default::default()
            },
            &mut init_ctx,
        );
        let _ = drain(&mut admin);
        let _ = drain(&mut member);

        // 1) Lookup-free hub calls fail closed for the member stream while admin still receives them.
        hub.broadcast(Event::shared(
            json!({ "kind": "message", "threadId": "t-sec", "message": { "id": "m-secret" } }),
        ));
        hub.send_bot(&["t-sec"], None, &Obj::new(), |_| secret_bot.clone());
        assert_eq!(drain(&mut admin).len(), 2);
        assert!(drain(&mut member).is_empty());

        let mut replay_no_lookup = hub.subscribe(
            Some("s:0"),
            None,
            ClientOptions {
                admin: false,
                member_viewer: true,
                filter: Some(Box::new(MemberStreamFilter::new(viewer.clone(), &roster))),
                ..Default::default()
            },
        );
        let no_lookup_frames = drain(&mut replay_no_lookup);
        assert_eq!(no_lookup_frames.len(), 1);
        assert!(no_lookup_frames[0].contains("\"resumed\":false"));
        drop(replay_no_lookup);

        // 2) With a live roster, hidden frames drop, already-seen bots never call `fresh_bot`, and
        //    a newly visible bot calls `fresh_bot` once and strips restricted fields.
        let mut lookup = CountingLookup {
            bots: roster.clone(),
            fresh: None,
            fresh_calls: 0,
        };
        hub.broadcast_with(
            Event::shared(
                json!({ "kind": "message", "threadId": "t-sec", "message": { "id": "m-sec-2" } }),
            ),
            &mut lookup,
        );
        hub.broadcast_with(
            Event::shared(
                json!({ "kind": "bot", "bot": { "id": "pub", "name": "Pub2", "visibility": "everyone", "vpsAlias": "pub-box" } }),
            ),
            &mut lookup,
        );
        assert_eq!(lookup.fresh_calls, 0);
        let member_frames = drain(&mut member);
        assert_eq!(member_frames.len(), 1);
        assert!(member_frames[0].contains("\"name\":\"Pub2\""));
        assert!(!member_frames[0].contains("visibility"));
        assert!(!member_frames[0].contains("vpsAlias"));

        // Re-open `sec` and send its bot frame: `fresh_bot` is called once and merged.
        let mut opened_sec = secret_bot.clone();
        opened_sec.insert("visibility".into(), json!("everyone"));
        let mut fresh_sec = opened_sec.clone();
        fresh_sec.insert("messages".into(), json!([{ "id": "m-fresh" }]));
        lookup.bots[1] = opened_sec;
        lookup.fresh = Some(("sec".to_owned(), fresh_sec));
        hub.broadcast_with(
            Event::shared(
                json!({ "kind": "bot", "bot": { "id": "sec", "name": "Opened", "visibility": "everyone", "vpsAlias": "sec-box" } }),
            ),
            &mut lookup,
        );
        assert_eq!(lookup.fresh_calls, 1);
        let reopened_frames = drain(&mut member);
        assert_eq!(reopened_frames.len(), 1);
        assert!(reopened_frames[0].contains("\"m-fresh\""));
        assert!(reopened_frames[0].contains("\"name\":\"Opened\""));
        assert!(!reopened_frames[0].contains("vpsAlias"));
    }
}
