//! What clients are sent: `wireTask`, `wireBot` and `publicBot` of `server/index.ts`, `toWireTask` and
//! `projectBotForTask` of `server/store.ts`, the message pages of `server/host/message-pages.ts`,
//! `mainThread` of `server/main-thread.ts` and `nextOpenThread` of the phone protocol's `wire.ts`.
//!
//! Team Cloud additions to a thread's wire form (its inbox, who asked, hand-off status, keep-warm) are
//! not here: a personal place sends none of them.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::js::{
    Obj, assign, clean, clean_bot_obj, clean_bot_value, get, get_bool, get_i64, get_str,
    is_undefined, tool_result_prefix, trim, truthy, undefined, utf16_len, without,
};
use crate::store::{Page, Res, Store};
use crate::visibility::VisibleSet;

pub const DEFAULT_PAGE: usize = 50;
const MESSAGE_PAGE_MAX: usize = 200;
/// How much of a tool step's output a page or a live frame carries.
const TOOL_OUTPUT_PREVIEW: usize = 1_000;

/// `pageSize`: a page size from the query string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageSize {
    Absent,
    Bad,
    Size(usize),
}

impl PageSize {
    pub fn limit(self) -> Option<usize> {
        match self {
            Self::Size(size) => Some(size),
            _ => None,
        }
    }
}

pub fn page_size(raw: Option<&str>) -> PageSize {
    let Some(raw) = raw else {
        return PageSize::Absent;
    };
    match openmausbot_runtime::js::to_number(raw) {
        Some(size) if size.fract() == 0.0 && size >= 0.0 && size.is_finite() => {
            PageSize::Size((size as usize).min(MESSAGE_PAGE_MAX))
        }
        _ => PageSize::Bad,
    }
}

/// `slimMessage` (`server/host/message-pages.ts:18-22`): strips `png` from screen frames and marks
/// `hasImage: true`, without clipping plain tool output.
pub fn slim_message(message: &Obj) -> Value {
    let mut slim = message.clone();
    if get_str(message, "kind") == Some("screen") && truthy(get(message, "png")) {
        slim = without(message, &["png"]);
        slim.insert("hasImage".into(), Value::Bool(true));
    }
    clean(&Value::Object(slim))
}

/// `pageMessage`: a screen frame without its picture, a plain tool step's long output cut to a preview.
pub fn page_message(message: &Obj) -> Value {
    let mut slim = message.clone();
    if get_str(message, "kind") == Some("screen") && truthy(get(message, "png")) {
        slim = without(message, &["png"]);
        slim.insert("hasImage".into(), Value::Bool(true));
    }
    let plain_step = get_str(message, "kind") == Some("activity")
        && !["relay", "roomRequest", "comm", "threadRef"]
            .iter()
            .any(|key| truthy(get(message, key)));
    if plain_step
        && let Some(Value::Object(tool)) = get(message, "tool")
        && let Some(output) =
            get_str(tool, "output").filter(|output| utf16_len(output) > TOOL_OUTPUT_PREVIEW)
    {
        let mut clipped = tool.clone();
        clipped.insert(
            "output".into(),
            json!(tool_result_prefix(output, TOOL_OUTPUT_PREVIEW)),
        );
        clipped.insert("clipped".into(), Value::Bool(true));
        slim.insert("tool".into(), Value::Object(clipped));
    }
    clean(&Value::Object(slim))
}

/// A page as it is spread into a response: `messages`, `hasMore` when the page is bounded, `activeLeafId`.
pub fn page_wire(page: &Page) -> Obj {
    let mut out = Obj::new();
    let messages: Vec<Value> = match page.has_more {
        Some(_) => page.messages.iter().map(page_message).collect(),
        None => page
            .messages
            .iter()
            .map(|message| clean(&Value::Object(message.clone())))
            .collect(),
    };
    out.insert("messages".into(), Value::Array(messages));
    if let Some(has_more) = page.has_more {
        out.insert("hasMore".into(), Value::Bool(has_more));
    }
    out.insert(
        "activeLeafId".into(),
        page.active_leaf_id
            .clone()
            .map_or(Value::Null, Value::String),
    );
    out
}

/// `approvalModeFor` (the gated `approval-mode-rs` unit).
pub fn approval_mode_for(bot: &Obj) -> Value {
    approval_mode_rs::port::approval_mode_for(Value::Object(bot.clone()))
        .unwrap_or_else(|_| json!("ask"))
}

/// `projectBotForTask`: the bot as one of its threads runs it.
pub fn project_bot_for_task(bot: &Obj, task: &Obj) -> Obj {
    let thread_id = get_str(task, "threadId").unwrap_or("");
    let mut view = bot.clone();
    view.insert("threadId".into(), json!(thread_id));
    let grant = get(bot, "approvalGrant").cloned();
    let elsewhere = grant
        .as_ref()
        .and_then(Value::as_object)
        .is_some_and(|g| get_bool(g, "threadOnly") && get_str(g, "threadId") != Some(thread_id));
    view.insert(
        "approvalGrant".into(),
        if elsewhere {
            undefined()
        } else {
            grant.unwrap_or_else(undefined)
        },
    );
    view.insert(
        "modelSelection".into(),
        get(task, "modelSelection")
            .or_else(|| get(bot, "modelSelection"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    view.insert(
        "resumeCursors".into(),
        task.get("resumeCursors")
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    if let Ok(Value::Object(approval)) = approval_mode_rs::port::thread_approval(
        Value::Object(task.clone()),
        Value::Object(bot.clone()),
    ) {
        assign(&mut view, &approval);
    }
    view.insert("unread".into(), Value::Bool(truthy(get(task, "unread"))));
    view.insert(
        "rewound".into(),
        task.get("rewound").cloned().unwrap_or_else(undefined),
    );
    view.insert(
        "pinnedMessageId".into(),
        task.get("pinnedMessageId")
            .cloned()
            .unwrap_or_else(undefined),
    );
    view.insert(
        "activity".into(),
        get(task, "activity")
            .cloned()
            .unwrap_or_else(|| json!("idle")),
    );
    view.insert("busy".into(), Value::Bool(truthy(get(task, "busy"))));
    view
}

/// `orderedThreadList`: pinned first, then most recent, then as listed.
fn ordered_thread_list<'a>(tasks: &[&'a Obj]) -> Vec<&'a Obj> {
    let mut ordered: Vec<(usize, &Obj)> = tasks.iter().copied().enumerate().collect();
    let recency = |task: &Obj| {
        get_i64(task, "lastThreadOrderAt")
            .or_else(|| get_i64(task, "createdAt"))
            .unwrap_or(0)
    };
    ordered.sort_by(|a, b| {
        get_bool(b.1, "pinned")
            .cmp(&get_bool(a.1, "pinned"))
            .then(recency(b.1).cmp(&recency(a.1)))
            .then(a.0.cmp(&b.0))
    });
    ordered.into_iter().map(|(_, task)| task).collect()
}

/// `nextOpenThread`: the top row of the bot's thread list.
pub fn next_open_thread<'a>(tasks: &[&'a Obj], now: i64) -> Option<&'a Obj> {
    let own: Vec<&Obj> = tasks
        .iter()
        .copied()
        .filter(|task| !truthy(get(task, "routineRunId")))
        .collect();
    let open: Vec<&Obj> = own
        .iter()
        .copied()
        .filter(|task| get(task, "archivedAt").is_none())
        .collect();
    let snoozed =
        |task: &Obj| get_i64(task, "snoozedUntil").is_some_and(|until| until == 0 || until > now);
    let listed: Vec<&Obj> = open
        .iter()
        .copied()
        .filter(|task| {
            get_bool(task, "pinned")
                || !(truthy(get(task, "closedBy"))
                    || truthy(get(task, "openedBy"))
                    || snoozed(task))
        })
        .collect();
    [listed, open, own]
        .iter()
        .find_map(|candidates| ordered_thread_list(candidates).first().copied())
}

/// `mainThread`: the open thread the person last wrote in, else the selected one, else the oldest.
fn main_thread(tasks: &[&Obj], selected: Option<&str>, chosen: Option<&str>) -> Option<String> {
    let id = |task: &Obj| get_str(task, "threadId").map(str::to_owned);
    let own: Vec<&Obj> = tasks
        .iter()
        .copied()
        .filter(|task| !truthy(get(task, "routineRunId")))
        .collect();
    let open: Vec<&Obj> = own
        .iter()
        .copied()
        .filter(|task| get(task, "archivedAt").is_none())
        .collect();
    if let Some(chosen) = chosen.filter(|chosen| {
        open.iter()
            .any(|task| get_str(task, "threadId") == Some(chosen))
    }) {
        return Some(chosen.to_owned());
    }
    let mut asked: Option<&Obj> = None;
    for task in &open {
        if get_i64(task, "askedAt").unwrap_or(-1)
            > asked
                .and_then(|latest| get_i64(latest, "askedAt"))
                .unwrap_or(-1)
        {
            asked = Some(task);
        }
    }
    if let Some(found) = asked.and_then(id).or_else(|| {
        open.iter()
            .find(|task| get_str(task, "threadId") == selected)
            .and_then(|task| id(task))
    }) {
        return Some(found);
    }
    // `oldestThread`.
    let candidates = if open.is_empty() { &own } else { &open };
    let mut oldest: Option<&Obj> = None;
    for task in candidates {
        if oldest.is_none_or(|first| {
            get_i64(task, "createdAt").unwrap_or(0) < get_i64(first, "createdAt").unwrap_or(0)
        }) {
            oldest = Some(task);
        }
    }
    oldest.and_then(id)
}

/// `toWireTask` then `wireTask`: no engine session ids, the model the thread runs, whether it follows its bot's.
pub fn wire_task(task: &Obj, bot_model: Option<&Value>) -> Obj {
    const PRIVATE: [&str; 8] = [
        "resumeCursors",
        "lastInstanceId",
        "handedMessages",
        "appliedCompactionId",
        "contextFloor",
        "lastContextModel",
        "surfaceSource",
        "askedAt",
    ];
    let mut wire = without(task, &PRIVATE);
    let own_model = get(task, "modelSelection").cloned();
    wire.insert(
        "modelSelection".into(),
        own_model
            .clone()
            .or_else(|| bot_model.cloned())
            .unwrap_or(Value::Null),
    );
    wire.insert("followsBotModel".into(), Value::Bool(own_model.is_none()));
    if get_str(task, "surfaceSource") == Some("auto") && get(&wire, "surface").is_some() {
        wire.insert("surfaceAuto".into(), Value::Bool(true));
    }
    // Snoozes heal on read against the server clock; the 0 sentinel ("until new activity") survives reads.
    let snoozed_until = wire
        .shift_remove("snoozedUntil")
        .filter(|until| !is_undefined(until));
    wire.insert("waitingForTeammates".into(), Value::Bool(false));
    if let Some(until) = snoozed_until
        && until
            .as_i64()
            .is_some_and(|until| until == 0 || until > crate::js::now_ms())
    {
        wire.insert("snoozedUntil".into(), until);
    }
    wire
}

/// `PROVENANCE_NOTE` (`src/lib/peer-message.ts:15-16`).
fn provenance_note() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\[(?:From @([^·\]]+?) \(bot\) · (message|assignment) · |(Message from|Delegated by|Thread opened by) @([^,\]]+), another bot in this OpenMausBot workspace)[^\]]*\]",
        )
        .expect("PROVENANCE_NOTE regex must compile")
    })
}

/// `peerLine(row) !== null` (`src/lib/peer-message.ts:26-39`).
fn is_peer_line(row: &Obj) -> bool {
    if get_str(row, "role") != Some("user") {
        return false;
    }
    // `message.peerAsk?.name ?? (note?.[1] ?? note?.[4])?.trim()`: JS `??` only falls back on
    // `null` / `undefined`, never on `""`.
    if let Some(peer_name) = get(row, "peerAsk")
        .and_then(Value::as_object)
        .and_then(|peer| get(peer, "name"))
        .filter(|value| !value.is_null())
    {
        return truthy(Some(peer_name));
    }
    let text = get_str(row, "text").unwrap_or("");
    let Some(caps) = provenance_note().captures(text) else {
        return false;
    };
    caps.get(1)
        .or_else(|| caps.get(4))
        .is_some_and(|matched| !trim(matched.as_str()).is_empty())
}

/// `isPerson` (`server/host/snapshot-tail.ts:16`).
fn is_person(row: &Obj) -> bool {
    get_str(row, "role") == Some("user") && !is_peer_line(row)
}

/// `!isReceipt({ kind: row.kind ?? "" })` (`src/lib/receipts.ts:1-3`, `server/host/snapshot-tail.ts:17`).
fn not_receipt(row: &Obj) -> bool {
    !matches!(
        get_str(row, "kind").unwrap_or(""),
        "digest" | "compaction" | "call"
    )
}

/// `previewable` (`server/host/snapshot-tail.ts:18`).
fn previewable(row: &Obj) -> bool {
    not_receipt(row) && get_str(row, "kind") != Some("screen")
}

/// `branchOf(rows, leafId)` (`server/host/snapshot-tail.ts:8-14`): indices into `rows`, oldest
/// first, walking `parentId` up from `leafId`, or every row when `leafId` is absent or not held.
fn branch_of(rows: &[Obj], leaf_id: Option<&str>) -> Vec<usize> {
    let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        if let Some(id) = get_str(row, "id") {
            by_id.insert(id, index);
        }
    }
    let Some(mut cur) = leaf_id
        .filter(|id| !id.is_empty())
        .and_then(|id| by_id.get(id).copied())
    else {
        return (0..rows.len()).collect();
    };
    let mut path = Vec::new();
    let mut visited = HashSet::new();
    while visited.insert(cur) {
        path.push(cur);
        match get_str(&rows[cur], "parentId")
            .filter(|parent| !parent.is_empty())
            .and_then(|parent| by_id.get(parent).copied())
        {
            Some(parent) => cur = parent,
            None => break,
        }
    }
    path.reverse();
    path
}

/// `readLines(rows, leafId, cursorId)` (`server/host/snapshot-tail.ts:27-48`): indices in `rows`
/// that a client reads from a conversation it is not showing.
fn read_lines(rows: &[Obj], leaf_id: Option<&str>, cursor_id: Option<&str>) -> Vec<usize> {
    let mut at: HashMap<&str, usize> = HashMap::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        if let Some(id) = get_str(row, "id") {
            at.insert(id, index);
        }
    }
    let branch = branch_of(rows, leaf_id);
    let newest = |from: &[usize], test: &dyn Fn(&Obj) -> bool| -> Option<usize> {
        from.iter()
            .rev()
            .copied()
            .find(|&index| test(&rows[index]))
            .and_then(|index| get_str(&rows[index], "id").and_then(|id| at.get(id).copied()))
    };
    let all: Vec<usize> = (0..rows.len()).collect();
    let on_branch: HashSet<usize> = branch.iter().copied().collect();
    let parents: HashSet<&str> = rows
        .iter()
        .filter_map(|row| get_str(row, "parentId"))
        .collect();
    let other_ends = rows.iter().enumerate().filter_map(|(index, row)| {
        let is_parent = get_str(row, "id").is_some_and(|id| parents.contains(id));
        (!on_branch.contains(&index) && !is_parent).then_some(index)
    });

    let divider_anchor = match (
        newest(&branch, &is_person),
        newest(&branch, &|row| {
            cursor_id.is_some_and(|cursor| get_str(row, "id") == Some(cursor))
        }),
    ) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };

    let mut indices = Vec::with_capacity(8 + rows.len());
    for candidate in [
        newest(&branch, &previewable),
        newest(&branch, &|row| {
            get_str(row, "role") == Some("user")
                || (previewable(row) && get_str(row, "kind") != Some("activity"))
        }),
        divider_anchor,
        newest(&all, &|row| get_str(row, "role") == Some("user")),
        newest(&all, &|row| {
            get_str(row, "kind") == Some("activity") && truthy(get(row, "tool"))
        }),
        newest(&all, &not_receipt),
        newest(&branch, &not_receipt),
        leaf_id
            .filter(|id| !id.is_empty())
            .and_then(|id| at.get(id).copied()),
    ]
    .into_iter()
    .flatten()
    {
        indices.push(candidate);
    }
    indices.extend(other_ends);
    indices
}

/// `heldTail(read, floor, limit, cursorId)` (`server/host/snapshot-tail.ts:54-59`) applied to an
/// already-fetched page of `limit` rows.
pub fn held_tail(mut page: Page, floor: usize, cursor_id: Option<&str>) -> Page {
    let mut start = page.messages.len().saturating_sub(floor);
    for index in read_lines(&page.messages, page.active_leaf_id.as_deref(), cursor_id) {
        start = start.min(index);
    }
    if start == 0 {
        page
    } else {
        page.messages = page.messages.split_off(start);
        page.has_more = Some(true);
        page
    }
}

impl Store {
    /// `botMainThread`.
    fn bot_main_thread(&self, bot: &Obj) -> Option<String> {
        let tasks: Vec<&Obj> = bot
            .get("tasks")
            .and_then(Value::as_array)
            .map(|tasks| tasks.iter().filter_map(Value::as_object).collect())
            .unwrap_or_default();
        main_thread(
            &tasks,
            get_str(bot, "threadId"),
            get_str(bot, "mainThreadChoice"),
        )
    }

    /// `wireBot`: engine session ids and host-only fields never leave; with `only_thread`, that thread alone.
    pub fn wire_bot(&self, bot: &Obj, only_thread: Option<&str>) -> Obj {
        const PRIVATE: [&str; 9] = [
            "resumeCursors",
            "tasks",
            "approvalGrant",
            "lastProfileRequestId",
            "lastTeamSetupReceipt",
            "packageBase",
            "assignedSkills",
            "mainThreadChoice",
            "home",
        ];
        let mut wire = without(bot, &PRIVATE);
        // Clients see Ask while an elevated grant awaits confirmation, never a grant that may still roll back.
        let pending = get(bot, "approvalGrant")
            .and_then(Value::as_object)
            .is_some_and(|grant| !get_bool(grant, "threadOnly"));
        if pending {
            wire.insert("approvalMode".into(), json!("ask"));
            wire.insert("autoApprove".into(), Value::Bool(false));
        } else {
            let mode = approval_mode_for(&wire);
            wire.insert("approvalMode".into(), mode);
        }
        wire.insert("waitingForTeammates".into(), Value::Bool(false));
        wire.insert(
            "mainThreadId".into(),
            self.bot_main_thread(bot)
                .map_or_else(undefined, Value::String),
        );
        let avatar = get(&wire, "avatarUrl").cloned().unwrap_or(Value::Null);
        wire.insert("avatarUrl".into(), avatar);
        if let Some(tasks) = bot.get("tasks").and_then(Value::as_array) {
            let wired: Vec<Value> = tasks
                .iter()
                .filter_map(Value::as_object)
                .filter(|task| {
                    only_thread.is_none_or(|only| get_str(task, "threadId") == Some(only))
                })
                .map(|task| Value::Object(wire_task(task, get(bot, "modelSelection"))))
                .collect();
            wire.insert("tasks".into(), Value::Array(wired));
        }
        wire
    }

    /// `publicBot`: the bot with its open thread's newest page.
    pub fn public_bot(&mut self, bot_id: &str) -> Res<Value> {
        self.public_bot_for(bot_id, &VisibleSet::all())
    }

    /// `memberBot(publicBot(bot), visible)` (`server/index.ts:12570`): strips member-restricted
    /// fields (`vpsAlias`, and `visibility` when `!visible.everything()`) from wire bot responses.
    pub fn public_bot_for(&mut self, bot_id: &str, visible: &VisibleSet) -> Res<Value> {
        let bot = self.bot(bot_id).cloned().ok_or("no such bot")?;
        let mut wired = self.wire_bot(&bot, None);
        let page =
            self.message_page(get_str(&bot, "threadId").unwrap_or(""), Some(DEFAULT_PAGE))?;
        assign(&mut wired, &page_wire(&page));
        Ok(Value::Object(visible.member_bot(clean_bot_obj(&wired))))
    }

    /// `shownBot` (`GET /api/bots`): `tasks` is always there, narrowed for `visible`, and the open
    /// thread's page as asked for.
    pub fn shown_bot(&mut self, bot_id: &str, limit: Option<usize>) -> Res<Value> {
        self.shown_bot_for(bot_id, limit, &VisibleSet::all())
    }

    /// `shownBot(bot, visible, limit)` (`server/routes/threads.ts:89-97`): narrows via `memberBot`
    /// before spreading the selected thread's message page.
    pub fn shown_bot_for(
        &mut self,
        bot_id: &str,
        limit: Option<usize>,
        visible: &VisibleSet,
    ) -> Res<Value> {
        self.shown_bot_for_tail(bot_id, limit, None, visible)
    }

    /// `shownBot(bot, visible, limit, tail)` (`server/routes/threads.ts:89-97`): narrows via
    /// `memberBot`, then applies `heldTail` when `tail` and `limit` are both present and
    /// `tail < limit`.
    pub fn shown_bot_for_tail(
        &mut self,
        bot_id: &str,
        limit: Option<usize>,
        tail: Option<usize>,
        visible: &VisibleSet,
    ) -> Res<Value> {
        let bot = self.bot(bot_id).cloned().ok_or("no such bot")?;
        let mut wired = self.wire_bot(&bot, None);
        if !wired.contains_key("tasks") {
            wired.insert("tasks".into(), json!([]));
        }
        let mut shown = visible.member_bot(wired);
        let page = match get_str(&shown, "threadId").map(str::to_owned) {
            Some(thread_id) => {
                let cursor = shown
                    .get("tasks")
                    .and_then(Value::as_array)
                    .and_then(|tasks| {
                        tasks
                            .iter()
                            .filter_map(Value::as_object)
                            .find(|task| get_str(task, "threadId") == Some(thread_id.as_str()))
                    })
                    .and_then(|task| get_str(task, "lastReadMessageId"))
                    .map(str::to_owned);
                match (tail, limit) {
                    (Some(floor), Some(page_limit)) if floor < page_limit => held_tail(
                        self.message_page(&thread_id, Some(page_limit))?,
                        floor,
                        cursor.as_deref(),
                    ),
                    _ => self.message_page(&thread_id, limit)?,
                }
            }
            None => Page {
                messages: Vec::new(),
                has_more: Some(false),
                active_leaf_id: None,
            },
        };
        assign(&mut shown, &page_wire(&page));
        Ok(clean_bot_value(&shown))
    }

    /// A thread as `TaskResponse.task` carries it.
    pub fn wire_task_of(&self, bot_id: &str, task: &Obj) -> Value {
        clean(&Value::Object(wire_task(
            task,
            self.bot(bot_id).and_then(|bot| get(bot, "modelSelection")),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::obj;

    #[test]
    fn page_size_reads_like_number() {
        assert_eq!(page_size(None), PageSize::Absent);
        assert_eq!(page_size(Some("0")), PageSize::Size(0));
        assert_eq!(page_size(Some("")), PageSize::Size(0));
        assert_eq!(page_size(Some(" 7 ")), PageSize::Size(7));
        assert_eq!(page_size(Some("1e2")), PageSize::Size(100));
        assert_eq!(page_size(Some("999")), PageSize::Size(200));
        assert_eq!(page_size(Some("abc")), PageSize::Bad);
        assert_eq!(page_size(Some("-1")), PageSize::Bad);
        assert_eq!(page_size(Some("1.5")), PageSize::Bad);
    }

    #[test]
    fn long_tool_output_is_previewed_only_on_plain_steps() {
        let long = "x".repeat(1_500);
        let step = obj(
            json!({ "id": "m", "kind": "activity", "tool": { "name": "Bash", "output": long } }),
        );
        let paged = page_message(&step);
        assert_eq!(paged["tool"]["output"].as_str().map(str::len), Some(1_000));
        assert_eq!(paged["tool"]["clipped"], json!(true));
        let relay = obj(
            json!({ "id": "m", "kind": "activity", "relay": { "to": "b" }, "tool": { "name": "Bash", "output": "y".repeat(1_500) } }),
        );
        assert_eq!(page_message(&relay)["tool"]["clipped"], Value::Null);
    }

    #[test]
    fn main_thread_follows_where_the_person_last_wrote() {
        let a = obj(json!({ "threadId": "a", "createdAt": 1 }));
        let b = obj(json!({ "threadId": "b", "createdAt": 2 }));
        let asked = obj(json!({ "threadId": "c", "createdAt": 3, "askedAt": 9 }));
        assert_eq!(
            main_thread(&[&a, &b], Some("b"), None).as_deref(),
            Some("b")
        );
        assert_eq!(
            main_thread(&[&a, &b], Some("gone"), None).as_deref(),
            Some("a")
        );
        assert_eq!(
            main_thread(&[&a, &b, &asked], Some("b"), None).as_deref(),
            Some("c")
        );
        assert_eq!(
            main_thread(&[&a, &b, &asked], Some("b"), Some("a")).as_deref(),
            Some("a")
        );
    }

    #[test]
    fn the_next_open_thread_is_the_most_recent_listed_one() {
        let old = obj(json!({ "threadId": "old", "createdAt": 1 }));
        let recent = obj(json!({ "threadId": "recent", "createdAt": 2, "lastThreadOrderAt": 50 }));
        let pinned = obj(json!({ "threadId": "pinned", "createdAt": 0, "pinned": true }));
        let routine = obj(json!({ "threadId": "run", "createdAt": 99, "routineRunId": "r" }));
        assert_eq!(
            next_open_thread(&[&old, &recent, &routine], 0).and_then(|t| get_str(t, "threadId")),
            Some("recent")
        );
        assert_eq!(
            next_open_thread(&[&old, &recent, &pinned], 0).and_then(|t| get_str(t, "threadId")),
            Some("pinned")
        );
        assert!(next_open_thread(&[], 0).is_none());
    }

    #[test]
    fn held_tail_matches_snapshot_tail_rules_for_person_peer_cursor_branches_and_legacy() {
        let mk_tool = |i: usize| {
            obj(json!({
                "id": format!("m{i}"),
                "at": i,
                "parentId": if i == 0 { Value::Null } else { json!(format!("m{}", i - 1)) },
                "role": "bot",
                "kind": "activity",
                "tool": { "name": "Bash", "ok": true, "input": "{}" },
            }))
        };
        // 1) Stops at floor when person spoke last; reaches back past peer provenance note to real person.
        let mut rows: Vec<Obj> = (0..300).map(mk_tool).collect();
        rows[299] = obj(json!({
            "id": "m299", "at": 299, "parentId": "m298",
            "role": "user", "kind": "text", "text": "next?",
        }));
        let page = Page {
            messages: rows[100..].to_vec(),
            has_more: Some(true),
            active_leaf_id: Some("m299".to_owned()),
        };
        let tailed = held_tail(page, 20, None);
        assert_eq!(tailed.messages.len(), 20);
        assert_eq!(tailed.has_more, Some(true));

        rows[250] = obj(json!({
            "id": "m250", "at": 250, "parentId": "m249",
            "role": "user", "kind": "text", "text": "do it",
        }));
        rows[270] = obj(json!({
            "id": "m270", "at": 270, "parentId": "m269",
            "role": "bot", "kind": "text", "text": "done",
        }));
        rows[299] = obj(json!({
            "id": "m299", "at": 299, "parentId": "m298",
            "role": "user", "kind": "text",
            "text": "[From @Scout (bot) · message · reply expected] hi",
        }));
        let page = Page {
            messages: rows[100..].to_vec(),
            has_more: Some(true),
            active_leaf_id: Some("m299".to_owned()),
        };
        let tailed = held_tail(page.clone(), 20, None);
        assert_eq!(get_str(&tailed.messages[0], "id"), Some("m250"));
        assert_eq!(tailed.has_more, Some(true));

        // 2) Cursor newer than person line pulls the divider anchor forward (floor m280 bounds the
        //    tail because peer user line m299 satisfies `role == "user"`); without any user line,
        //    an older non-activity previewable bot reply (m270) still pins the tail behind the floor.
        let with_cursor = held_tail(page, 20, Some("m285"));
        assert_eq!(get_str(&with_cursor.messages[0], "id"), Some("m280"));
        assert_eq!(with_cursor.has_more, Some(true));
        rows[250] = mk_tool(250);
        rows[299] = mk_tool(299);
        let with_cursor_and_tool_tip = held_tail(
            Page {
                messages: rows[100..].to_vec(),
                has_more: Some(true),
                active_leaf_id: Some("m299".to_owned()),
            },
            20,
            Some("m285"),
        );
        assert_eq!(
            get_str(&with_cursor_and_tool_tip.messages[0], "id"),
            Some("m270")
        );
        assert_eq!(with_cursor_and_tool_tip.has_more, Some(true));

        // 3) Conversation shorter than floor stays whole and preserves `hasMore: false`.
        let short: Vec<Obj> = (0..12).map(mk_tool).collect();
        let short_page = Page {
            messages: short.clone(),
            has_more: Some(false),
            active_leaf_id: Some("m11".to_owned()),
        };
        let short_tail = held_tail(short_page, 20, None);
        assert_eq!(short_tail.messages.len(), 12);
        assert_eq!(short_tail.has_more, Some(false));

        // 4) Legacy rows with no active leaf still get a short tail (`tail-review.test.ts:15`).
        let legacy: Vec<Obj> = (0..200)
            .map(|i| {
                obj(json!({
                    "id": format!("r{i}"), "at": i, "parentId": Value::Null,
                    "role": "bot", "kind": "text", "text": format!("t{i}"),
                }))
            })
            .collect();
        let legacy_tail = held_tail(
            Page {
                messages: legacy,
                has_more: Some(true),
                active_leaf_id: None,
            },
            20,
            None,
        );
        assert_eq!(legacy_tail.messages.len(), 20);
        assert_eq!(legacy_tail.has_more, Some(true));

        // 5) Edited branch preserves the end of the original branch (`otherEnds`, `tail-review.test.ts:23`).
        let mut branched: Vec<Obj> = (0..60)
            .map(|i| {
                obj(json!({
                    "id": format!("o{i}"), "at": i,
                    "parentId": if i == 0 { Value::Null } else { json!(format!("o{}", i - 1)) },
                    "role": if i == 10 { "user" } else { "bot" },
                    "kind": "text",
                    "text": if i == 59 { "ORIGINAL BRANCH END".to_owned() } else { format!("o{i}") },
                }))
            })
            .collect();
        for i in 0..40 {
            branched.push(obj(json!({
                "id": format!("e{i}"), "at": 100 + i,
                "parentId": if i == 0 { json!("o9") } else { json!(format!("e{}", i - 1)) },
                "role": if i == 0 { "user" } else { "bot" },
                "kind": "text",
                "text": if i == 39 { "EDITED BRANCH END".to_owned() } else { format!("e{i}") },
            })));
        }
        let branch_tail = held_tail(
            Page {
                messages: branched,
                has_more: Some(false),
                active_leaf_id: Some("e39".to_owned()),
            },
            20,
            None,
        );
        assert_eq!(get_str(&branch_tail.messages[0], "id"), Some("o59"));
        assert_eq!(branch_tail.has_more, Some(true));
    }
}
