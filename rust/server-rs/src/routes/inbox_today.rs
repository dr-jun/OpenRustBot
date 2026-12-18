//! Place Inbox, Needs-You, and Today report routes (`server/routes/inbox.ts`,
//! `server/host/place-inbox.ts`, `server/routes/today.ts`, `server/today.ts`, F12).
//!
//! Not ported (`501`):
//! - `GET /api/needs-you` and `GET /api/today` when `messages.db` has failed tool activity rows
//!   requiring full error/connection/credit classification, or when `routines.json` has recorded
//!   routine runs in the window.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::ask_question::is_persistent_question_card;
use crate::js::{Obj, clean, get_str, now_ms, slice_utf16, stringify_raw, trim, truthy, utf16_len};
use crate::store::{Store, write_atomic_mode};
use crate::turn::App;
use crate::visibility::{Viewer, VisibleSet};

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, failed, json_answer, param, refuse};

const PLACE_INBOX_FILE: &str = "place-inbox.json";
const MAX_LINES: usize = 2_000;
const MAX_SEEN_ASKS: usize = 2_000;
const KEEP_MS: i64 = 30 * 24 * 60 * 60_000;
const VIEW_ROWS: usize = 200;
const ROW_TEXT_MAX: usize = 4_000;
const NOTICE_TEXT_MAX: usize = 2_000;
const TODAY_MAX_LINES: usize = 300;
const TODAY_MAX_WINDOW_MS: i64 = 8 * 24 * 60 * 60_000;
const NEEDS_YOU_WINDOW_MS: i64 = 7 * 24 * 60 * 60_000;
const TITLE_CHARS: usize = 160;

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "ANY /api/inbox",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("inbox")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(inbox_root),
    },
    RouteSpec {
        label: "ANY /api/inbox/count",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("inbox"), Seg::Lit("count")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(inbox_count),
    },
    RouteSpec {
        label: "ANY /api/inbox/read-all",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("inbox"), Seg::Lit("read-all")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(inbox_read_all),
    },
    RouteSpec {
        label: "ANY /api/inbox/{id}/read",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("inbox"), Seg::Id, Seg::Lit("read")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(inbox_mark_read),
    },
    RouteSpec {
        label: "ANY /api/inbox/{id}/done",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("inbox"), Seg::Id, Seg::Lit("done")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(inbox_mark_done),
    },
    RouteSpec {
        label: "ANY /api/needs-you",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("needs-you")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(needs_you_route),
    },
    RouteSpec {
        label: "ANY /api/today",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("today")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(today_route),
    },
];

fn clip(text: &str, max: usize) -> String {
    let value = trim(text);
    if utf16_len(value) <= max {
        return value.to_owned();
    }
    let cut = max.saturating_sub(1);
    let sliced = slice_utf16(value, 0, cut);
    format!("{}…", sliced.trim_end())
}

fn plain_title(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.lines() {
        let stripped = line.trim_start_matches(|c: char| c.is_whitespace() || c == '#' || c == '>');
        lines.push(stripped);
    }
    let joined = lines.join(" ");
    let no_md = joined.replace("**", "").replace("__", "").replace('`', "");
    let collapsed: String = no_md.split_whitespace().collect::<Vec<_>>().join(" ");
    if utf16_len(&collapsed) <= TITLE_CHARS {
        collapsed
    } else {
        let sliced = slice_utf16(&collapsed, 0, TITLE_CHARS - 1);
        format!("{}…", sliced.trim_end())
    }
}

#[derive(Clone)]
struct InboxState {
    lines: Vec<Obj>,
    seen_asks: Vec<String>,
}

fn valid_id(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty() && utf16_len(s) <= 512)
}

fn valid_line(obj: &Obj) -> bool {
    valid_id(obj.get("id"))
        && valid_id(obj.get("botId"))
        && valid_id(obj.get("threadId"))
        && obj.get("groupId").is_none_or(|v| valid_id(Some(v)))
        && matches!(get_str(obj, "kind"), Some("message" | "result" | "notice"))
        && obj
            .get("from")
            .and_then(Value::as_str)
            .is_some_and(|s| utf16_len(s) <= 200)
        && obj
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|s| utf16_len(s) <= NOTICE_TEXT_MAX)
        && obj
            .get("at")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
}

fn load_inbox_state(data_dir: &std::path::Path) -> InboxState {
    let empty = InboxState {
        lines: Vec::new(),
        seen_asks: Vec::new(),
    };
    let Ok(text) = std::fs::read_to_string(data_dir.join(PLACE_INBOX_FILE)) else {
        return empty;
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) else {
        return empty;
    };
    if root.get("version") != Some(&json!(1)) {
        return empty;
    }
    let Some(raw_lines) = root.get("lines").and_then(Value::as_array) else {
        return empty;
    };
    let Some(raw_seen) = root.get("seenAsks").and_then(Value::as_array) else {
        return empty;
    };
    if raw_lines.len() > MAX_LINES || raw_seen.len() > MAX_SEEN_ASKS {
        return empty;
    }
    let mut lines = Vec::with_capacity(raw_lines.len());
    for item in raw_lines {
        let Some(obj) = item.as_object() else {
            return empty;
        };
        if !valid_line(obj) {
            return empty;
        }
        let drop_handoff = get_str(obj, "kind") == Some("result")
            && obj.get("workingFor").is_some()
            && get_str(obj, "job").is_some_and(|j| Some(j) != get_str(obj, "threadId"));
        if !drop_handoff {
            lines.push(obj.clone());
        }
    }
    let mut seen_asks = Vec::with_capacity(raw_seen.len());
    let mut seen_set = HashSet::new();
    for item in raw_seen {
        if !valid_id(Some(item)) {
            return empty;
        }
        if let Some(id) = item.as_str()
            && seen_set.insert(id.to_owned())
        {
            seen_asks.push(id.to_owned());
        }
    }
    InboxState { lines, seen_asks }
}

fn save_inbox_state(data_dir: &std::path::Path, state: &mut InboxState, now: i64) {
    let cutoff = now - KEEP_MS;
    state.lines.retain(|line| {
        line.get("at")
            .and_then(Value::as_f64)
            .is_some_and(|at| at > cutoff as f64)
    });
    if state.lines.len() > MAX_LINES {
        let drop_n = state.lines.len() - MAX_LINES;
        state.lines.drain(0..drop_n);
    }
    if state.seen_asks.len() > MAX_SEEN_ASKS {
        let drop_n = state.seen_asks.len() - MAX_SEEN_ASKS;
        state.seen_asks.drain(0..drop_n);
    }
    let payload = json!({
        "version": 1,
        "lines": state.lines,
        "seenAsks": state.seen_asks,
    });
    let _ = write_atomic_mode(
        &data_dir.join(PLACE_INBOX_FILE),
        &format!("{}\n", stringify_raw(&payload)),
        0o600,
    );
}

fn live_card_kind(card: &Obj) -> Option<&'static str> {
    if !truthy(card.get("requestId"))
        || truthy(card.get("answered"))
        || truthy(card.get("dismissed"))
        || truthy(card.get("expired"))
    {
        return None;
    }
    if truthy(card.get("skillRequest"))
        || truthy(card.get("routineRequest"))
        || truthy(card.get("profileRequest"))
        || truthy(card.get("modelRequest"))
        || truthy(card.get("teamSetupRequest"))
        || truthy(card.get("mcpRequest"))
        || truthy(card.get("quotaSwitch"))
        || truthy(card.get("lendingLift"))
    {
        return Some("review");
    }
    Some(if truthy(card.get("tool")) {
        "approval"
    } else {
        "question"
    })
}

fn person_wait_kind(msg: &Obj) -> Option<(&'static str, String)> {
    match get_str(msg, "kind") {
        Some("secret") => {
            let s = msg.get("secret")?.as_object()?;
            if truthy(s.get("provided"))
                || truthy(s.get("dismissed"))
                || truthy(s.get("superseded"))
                || truthy(s.get("resumed"))
                || truthy(s.get("stopped"))
            {
                return None;
            }
            Some(("password", get_str(s, "label").unwrap_or("").to_owned()))
        }
        Some("signin") => {
            let s = msg.get("signIn")?.as_object()?;
            let waits = matches!(
                get_str(s, "status"),
                Some("waiting" | "signing-in" | "needs-code")
            ) && !truthy(s.get("dismissed"));
            if !waits || truthy(s.get("resumed")) || truthy(s.get("stopped")) {
                return None;
            }
            let label = get_str(s, "instruction")
                .filter(|v| !v.is_empty())
                .or_else(|| get_str(s, "site"))
                .unwrap_or("")
                .to_owned();
            Some(("sign-in", label))
        }
        Some("connector") => {
            let c = msg.get("connector")?.as_object()?;
            if get_str(c, "status") == Some("connected")
                || truthy(c.get("dismissed"))
                || truthy(c.get("superseded"))
                || truthy(c.get("resumed"))
                || truthy(c.get("stopped"))
            {
                return None;
            }
            if get_str(c, "resumeKey").is_some_and(|k| k.starts_with("first-hour-")) {
                return None;
            }
            Some(("connect", get_str(c, "label").unwrap_or("").to_owned()))
        }
        Some("options") => {
            if truthy(msg.get("inbox")) {
                return None;
            }
            let card = msg.get("card")?.as_object()?;
            if truthy(card.get("quotaSwitch"))
                || truthy(card.get("teamMemoryRequest"))
                || truthy(card.get("autoApplied"))
            {
                return None;
            }
            let kind = live_card_kind(card)?;
            let label = get_str(card, "subtitle")
                .filter(|v| !v.is_empty())
                .or_else(|| get_str(card, "title"))
                .unwrap_or("")
                .to_owned();
            Some((kind, label))
        }
        _ => None,
    }
}

fn person_wrote(msg: &Obj) -> bool {
    get_str(msg, "role") == Some("user")
        && !truthy(msg.get("peerAsk"))
        && !truthy(msg.get("relayed"))
        && get_str(msg, "via") != Some("api")
        && !truthy(msg.get("automated"))
}

fn overtaken_questions(path: &[Obj]) -> HashSet<String> {
    let mut passed = HashSet::new();
    let mut spoke = false;
    for row in path.iter().rev() {
        if person_wrote(row) {
            spoke = true;
        } else if spoke
            && person_wait_kind(row).is_some_and(|(k, _)| k == "question")
            && let Some(id) = get_str(row, "id")
        {
            passed.insert(id.to_owned());
        }
    }
    passed
}

fn may_answer_card(store: &Store, request: &Incoming<'_>, thread_id: &str, card: &Obj) -> bool {
    if request.is_paired_session && !request.is_admin {
        if truthy(card.get("outsideWrite")) || truthy(card.get("teamMemoryRequest")) {
            return false;
        }
        if let Some(starter) = store.thread_starter(thread_id)
            && request.actor_key.as_deref() != Some(starter)
        {
            return false;
        }
    }
    true
}

fn thread_title_of(store: &Store, bot_id: &str, thread_id: &str) -> String {
    store
        .task_by_thread(bot_id, thread_id)
        .and_then(|t| get_str(t, "title"))
        .or_else(|| store.bot(bot_id).and_then(|b| get_str(b, "name")))
        .unwrap_or("")
        .to_owned()
}

fn all_bot_threads(store: &Store) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for bot in &store.bots {
        let Some(bot_id) = get_str(bot, "id") else {
            continue;
        };
        if let Some(tasks) = bot.get("tasks").and_then(Value::as_array) {
            for task in tasks.iter().filter_map(Value::as_object) {
                if let Some(tid) = get_str(task, "threadId")
                    && seen.insert(tid.to_owned())
                {
                    out.push((bot_id.to_owned(), tid.to_owned()));
                }
            }
        }
        if let Some(tid) = get_str(bot, "threadId")
            && seen.insert(tid.to_owned())
        {
            out.push((bot_id.to_owned(), tid.to_owned()));
        }
    }
    out
}

struct InboxRowEntry {
    id: String,
    tab: &'static str,
    at: f64,
    unread: bool,
    copy_of: Option<String>,
    json: Value,
}

fn collect_ask_rows(
    store: &mut Store,
    request: &Incoming<'_>,
    visible: &VisibleSet,
    seen_asks: &HashSet<&str>,
) -> Result<Vec<InboxRowEntry>, String> {
    if request.is_service {
        return Ok(Vec::new());
    }
    let bot_threads = all_bot_threads(store);
    let mut raw_open: Vec<(String, Obj)> = Vec::new();
    for (_, thread_id) in &bot_threads {
        if !visible.thread(thread_id, &store.bots) {
            continue;
        }
        let msgs = store.messages_for(thread_id)?.clone();
        for msg in msgs {
            if get_str(&msg, "kind") != Some("options")
                || truthy(msg.get("helperIntro"))
                || truthy(msg.get("inbox"))
            {
                continue;
            }
            let Some(card) = msg.get("card").and_then(Value::as_object) else {
                continue;
            };
            if !truthy(card.get("requestId"))
                || truthy(card.get("answered"))
                || truthy(card.get("dismissed"))
                || truthy(card.get("expired"))
            {
                continue;
            }
            raw_open.push((thread_id.clone(), msg));
        }
    }
    raw_open.sort_by(|a, b| {
        let ta = a.1.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let tb = b.1.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        ta.total_cmp(&tb)
    });

    let mut passed_cache: HashMap<String, HashSet<String>> = HashMap::new();
    let mut by_key: HashMap<String, InboxRowEntry> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for (thread_id, msg) in raw_open {
        let Some(card) = msg.get("card").and_then(Value::as_object) else {
            continue;
        };
        if person_wait_kind(&msg).is_none() || !may_answer_card(store, request, &thread_id, card) {
            continue;
        }
        let msg_id = get_str(&msg, "id").unwrap_or("").to_owned();
        let req_id = get_str(card, "requestId").unwrap_or("").to_owned();
        let passed = if let Some(cached) = passed_cache.get(&thread_id) {
            cached.contains(&msg_id)
        } else {
            let path = store.active_path(&thread_id)?;
            let set = overtaken_questions(&path);
            let hit = set.contains(&msg_id);
            passed_cache.insert(thread_id.clone(), set);
            hit
        };
        if passed {
            continue;
        }
        let from_bot_id = msg
            .get("from")
            .and_then(Value::as_object)
            .and_then(|f| get_str(f, "botId"));
        let bot = from_bot_id
            .and_then(|id| store.bot(id))
            .or_else(|| store.bot_by_thread(&thread_id));
        let Some(bot) = bot else {
            continue;
        };
        let bot_id = get_str(bot, "id").unwrap_or("").to_owned();
        let bot_name = get_str(bot, "name").unwrap_or("").to_owned();
        let title = thread_title_of(store, &bot_id, &thread_id);
        let at = msg.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let text = clip(
            get_str(card, "subtitle")
                .filter(|v| !v.is_empty())
                .or_else(|| get_str(card, "title"))
                .unwrap_or(""),
            ROW_TEXT_MAX,
        );
        let copy_of = msg
            .get("automation")
            .and_then(Value::as_object)
            .and_then(|a| get_str(a, "copyOf"))
            .map(str::to_owned);
        let unread = !seen_asks.contains(msg_id.as_str());
        let row_json = json!({
            "id": msg_id,
            "kind": "ask",
            "tab": "needs-you",
            "from": { "name": bot_name, "botId": bot_id },
            "origin": {
                "botId": bot_id,
                "threadId": thread_id,
                "title": title,
                "messageId": msg_id,
            },
            "text": text,
            "at": msg.get("at").cloned().unwrap_or(json!(0)),
            "unread": unread,
            "card": clean(&Value::Object(card.clone())),
        });
        let key = format!("{thread_id}\0{req_id}");
        if !by_key.contains_key(&key) {
            order.push(key.clone());
        }
        by_key.insert(
            key,
            InboxRowEntry {
                id: msg_id,
                tab: "needs-you",
                at,
                unread,
                copy_of,
                json: row_json,
            },
        );
    }
    Ok(order
        .into_iter()
        .filter_map(|k| by_key.remove(&k))
        .collect())
}

fn line_for(request: &Incoming<'_>, visible: &VisibleSet, bots: &[Obj], line: &Obj) -> bool {
    if request.is_service || line.get("guest").is_some() {
        return false;
    }
    get_str(line, "threadId").is_some_and(|tid| visible.thread(tid, bots))
}

fn line_answered_there(store: &mut Store, line: &Obj) -> Result<bool, String> {
    if get_str(line, "kind") != Some("message") {
        return Ok(false);
    }
    let Some(thread_id) = get_str(line, "threadId") else {
        return Ok(false);
    };
    let line_at = line.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    let line_id = get_str(line, "id");
    let until_reply = truthy(line.get("untilReply"));
    let msgs = store.messages_for(thread_id)?;
    for msg in msgs.iter().rev() {
        let at = msg.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        if at < line_at {
            break;
        }
        if get_str(msg, "role") == Some("user")
            && !truthy(msg.get("peerAsk"))
            && !truthy(msg.get("relayed"))
            && get_str(msg, "via") != Some("api")
            && (!until_reply || get_str(msg, "replyToId") == line_id)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn build_inbox_view(
    store: &mut Store,
    request: &Incoming<'_>,
    state: &InboxState,
) -> Result<(Value, usize), String> {
    let visible = VisibleSet::new(&store.bots, request.viewer.clone());
    let seen_set: HashSet<&str> = state.seen_asks.iter().map(String::as_str).collect();
    let mut rows = collect_ask_rows(store, request, &visible, &seen_set)?;

    for line in &state.lines {
        if !line_for(request, &visible, &store.bots, line) {
            continue;
        }
        let id = get_str(line, "id").unwrap_or("").to_owned();
        let bot_id = get_str(line, "botId").unwrap_or("").to_owned();
        let thread_id = get_str(line, "threadId").unwrap_or("").to_owned();
        let kind = get_str(line, "kind").unwrap_or("notice");
        let done = truthy(line.get("done"))
            || (kind == "result" && line.get("seen") == Some(&Value::Bool(true)))
            || line_answered_there(store, line)?;
        let tab = if done { "done" } else { "info" };
        let unread = !truthy(line.get("seen"));
        let at = line.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let focus = if kind == "message" {
            Some(id.clone())
        } else {
            store
                .messages_for(&thread_id)?
                .last()
                .and_then(|m| get_str(m, "id"))
                .map(str::to_owned)
        };
        let mut origin = Obj::new();
        origin.insert("botId".into(), json!(bot_id));
        origin.insert("threadId".into(), json!(thread_id));
        origin.insert(
            "title".into(),
            json!(thread_title_of(store, &bot_id, &thread_id)),
        );
        if let Some(gid) = get_str(line, "groupId") {
            origin.insert("groupId".into(), json!(gid));
        }
        if let Some(msg_id) = focus {
            origin.insert("messageId".into(), json!(msg_id));
        }
        let mut row = Obj::new();
        row.insert("id".into(), json!(id));
        row.insert("kind".into(), json!(kind));
        row.insert("tab".into(), json!(tab));
        row.insert(
            "from".into(),
            json!({
                "name": get_str(line, "from").unwrap_or(""),
                "botId": bot_id,
            }),
        );
        if let Some(wf) = line.get("workingFor") {
            row.insert("workingFor".into(), wf.clone());
        }
        row.insert("origin".into(), Value::Object(origin));
        row.insert(
            "text".into(),
            json!(clip(get_str(line, "text").unwrap_or(""), ROW_TEXT_MAX)),
        );
        row.insert("at".into(), line.get("at").cloned().unwrap_or(json!(0)));
        row.insert("unread".into(), Value::Bool(unread));
        if kind == "message" {
            row.insert("replies".into(), Value::Bool(true));
        }
        rows.push(InboxRowEntry {
            id,
            tab,
            at,
            unread,
            copy_of: None,
            json: Value::Object(row),
        });
    }

    rows.sort_by(|a, b| b.at.total_cmp(&a.at));
    let mut kept: Vec<InboxRowEntry> = Vec::with_capacity(rows.len().min(VIEW_ROWS));
    let mut done_rows = Vec::new();
    for entry in rows {
        if entry.tab != "done" {
            kept.push(entry);
        } else {
            done_rows.push(entry);
        }
    }
    kept.extend(done_rows);
    kept.truncate(VIEW_ROWS);

    let shown: HashSet<String> = kept.iter().map(|r| r.id.clone()).collect();
    let final_rows: Vec<InboxRowEntry> = kept
        .into_iter()
        .filter(|r| !r.copy_of.as_ref().is_some_and(|c| shown.contains(c)))
        .collect();
    let waiting_count = final_rows
        .iter()
        .filter(|r| r.tab == "needs-you" || (r.tab == "info" && r.unread))
        .count();
    let wire_rows: Vec<Value> = final_rows.into_iter().map(|r| r.json).collect();
    Ok((
        json!({
            "botId": Value::Null,
            "threadId": Value::Null,
            "rows": wire_rows,
            "anchor": Value::Null,
        }),
        waiting_count,
    ))
}

fn inbox_root(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    if request.method != "GET" {
        return refuse(405, "method not allowed");
    }
    let state = load_inbox_state(app.data_dir());
    let mut store = app.store();
    match build_inbox_view(&mut store, &request, &state) {
        Ok((view, _)) => json_answer(200, view),
        Err(error) => failed(error),
    }
}

fn inbox_count(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    if request.method != "GET" {
        return refuse(405, "method not allowed");
    }
    let state = load_inbox_state(app.data_dir());
    let mut store = app.store();
    match build_inbox_view(&mut store, &request, &state) {
        Ok((_, count)) => json_answer(200, json!({ "count": count })),
        Err(error) => failed(error),
    }
}

fn inbox_read_all(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    if request.method != "POST" {
        return refuse(405, "method not allowed");
    }
    let mut state = load_inbox_state(app.data_dir());
    let mut store = app.store();
    let visible = VisibleSet::new(&store.bots, request.viewer.clone());
    let mut changed = false;
    for line in &mut state.lines {
        if !truthy(line.get("seen")) && line_for(&request, &visible, &store.bots, line) {
            line.insert("seen".into(), Value::Bool(true));
            changed = true;
        }
    }
    let seen_set: HashSet<&str> = state.seen_asks.iter().map(String::as_str).collect();
    let asks = match collect_ask_rows(&mut store, &request, &visible, &seen_set) {
        Ok(asks) => asks,
        Err(error) => return failed(error),
    };
    let mut to_add = Vec::new();
    for ask in asks {
        if !seen_set.contains(ask.id.as_str()) {
            to_add.push(ask.id);
        }
    }
    if !to_add.is_empty() {
        state.seen_asks.extend(to_add);
        changed = true;
    }
    if changed {
        save_inbox_state(app.data_dir(), &mut state, now_ms());
    }
    match build_inbox_view(&mut store, &request, &state) {
        Ok((view, _)) => json_answer(200, view),
        Err(error) => failed(error),
    }
}

fn inbox_mark_read(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    if request.method != "POST" {
        return refuse(405, "method not allowed");
    }
    let line_id = params[0];
    let mut state = load_inbox_state(app.data_dir());
    let mut store = app.store();
    let visible = VisibleSet::new(&store.bots, request.viewer.clone());
    if let Some(line) = state.lines.iter_mut().find(|one| {
        get_str(one, "id") == Some(line_id) && line_for(&request, &visible, &store.bots, one)
    }) {
        if !truthy(line.get("seen")) {
            line.insert("seen".into(), Value::Bool(true));
            save_inbox_state(app.data_dir(), &mut state, now_ms());
        }
        return match build_inbox_view(&mut store, &request, &state) {
            Ok((view, _)) => json_answer(200, view),
            Err(error) => failed(error),
        };
    }
    let seen_set: HashSet<&str> = state.seen_asks.iter().map(String::as_str).collect();
    let asks = match collect_ask_rows(&mut store, &request, &visible, &seen_set) {
        Ok(asks) => asks,
        Err(error) => return failed(error),
    };
    if !asks.iter().any(|row| row.id == line_id) {
        return json_answer(
            404,
            json!({
                "error": "That line is not in your inbox.",
                "errorKey": "serverError.inbox.lineMissing",
            }),
        );
    }
    if !seen_set.contains(line_id) {
        state.seen_asks.push(line_id.to_owned());
        save_inbox_state(app.data_dir(), &mut state, now_ms());
    }
    match build_inbox_view(&mut store, &request, &state) {
        Ok((view, _)) => json_answer(200, view),
        Err(error) => failed(error),
    }
}

fn inbox_mark_done(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    if request.method != "POST" {
        return refuse(405, "method not allowed");
    }
    let line_id = params[0];
    let mut state = load_inbox_state(app.data_dir());
    let mut store = app.store();
    let visible = VisibleSet::new(&store.bots, request.viewer.clone());
    if let Some(line) = state.lines.iter_mut().find(|one| {
        get_str(one, "id") == Some(line_id) && line_for(&request, &visible, &store.bots, one)
    }) {
        if !truthy(line.get("done")) {
            line.insert("done".into(), Value::Bool(true));
            line.insert("seen".into(), Value::Bool(true));
            save_inbox_state(app.data_dir(), &mut state, now_ms());
        }
        return match build_inbox_view(&mut store, &request, &state) {
            Ok((view, _)) => json_answer(200, view),
            Err(error) => failed(error),
        };
    }
    let seen_set: HashSet<&str> = state.seen_asks.iter().map(String::as_str).collect();
    let asks = match collect_ask_rows(&mut store, &request, &visible, &seen_set) {
        Ok(asks) => asks,
        Err(error) => return failed(error),
    };
    if asks.iter().any(|row| row.id == line_id) {
        return json_answer(
            409,
            json!({
                "error": "This waits on your answer: answer it, or close it, where it asks.",
                "errorKey": "serverError.inbox.answerRequired",
            }),
        );
    }
    json_answer(
        404,
        json!({
            "error": "That line is not in your inbox.",
            "errorKey": "serverError.inbox.lineMissing",
        }),
    )
}

fn question_text(card: &Obj) -> String {
    let from_qr = card
        .get("questionRequest")
        .and_then(Value::as_object)
        .and_then(|q| q.get("questions"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_object)
        .and_then(|q| get_str(q, "question"))
        .filter(|s| !s.is_empty());
    let from_req = (get_str(card, "requestType") == Some("question"))
        .then(|| get_str(card, "subtitle"))
        .flatten()
        .filter(|s| !s.is_empty());
    let raw = from_qr
        .or(from_req)
        .or_else(|| get_str(card, "title").filter(|s| !s.is_empty()))
        .or_else(|| get_str(card, "subtitle"))
        .unwrap_or("");
    plain_title(raw)
}

fn has_routines_or_runs(data_dir: &std::path::Path) -> (usize, bool) {
    let mut routine_count = 0usize;
    if let Ok(text) = std::fs::read_to_string(data_dir.join("routines.json"))
        && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text)
    {
        routine_count = items.len();
    }
    let has_runs = std::fs::read_to_string(data_dir.join("routine-runs.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_array().map(|a| !a.is_empty()))
        .unwrap_or(false);
    (routine_count, has_runs)
}

fn compute_needs_you(
    store: &mut Store,
    viewer: &Viewer,
    is_admin: bool,
    now: i64,
) -> Result<Vec<Value>, Answer> {
    let visible = VisibleSet::new(&store.bots, viewer.clone());
    let cutoff = (now - NEEDS_YOU_WINDOW_MS) as f64;
    let bot_threads = all_bot_threads(store);
    let mut rows: Vec<(String, String, Obj)> = Vec::new();
    for (bot_id, thread_id) in &bot_threads {
        if !visible.thread(thread_id, &store.bots) {
            continue;
        }
        let msgs = store.messages_for(thread_id).map_err(failed)?.clone();
        for msg in msgs {
            let at = msg.get("at").and_then(Value::as_f64).unwrap_or(-1.0);
            if at < cutoff {
                continue;
            }
            match get_str(&msg, "kind") {
                Some("options") => {
                    let Some(card) = msg.get("card").and_then(Value::as_object) else {
                        continue;
                    };
                    if !truthy(card.get("answered"))
                        && !truthy(card.get("dismissed"))
                        && !truthy(card.get("expired"))
                        && !truthy(msg.get("helperIntro"))
                        && !truthy(msg.get("inbox"))
                    {
                        rows.push((bot_id.clone(), thread_id.clone(), msg));
                    }
                }
                Some("activity") if is_admin => {
                    if let Some(tool) = msg.get("tool").and_then(Value::as_object)
                        && tool.get("ok") == Some(&Value::Bool(false))
                        && truthy(tool.get("name"))
                    {
                        return Err(Answer::NotPorted(
                            "classifying failed tool activity rows for /api/needs-you and /api/today is not ported"
                                .to_owned(),
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    rows.sort_by(|a, b| {
        let ta = a.2.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let tb = b.2.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        ta.total_cmp(&tb)
    });

    let mut items: HashMap<String, (f64, Value)> = HashMap::new();
    let mut asked_in: HashMap<String, String> = HashMap::new();
    for (owner_bot_id, thread_id, msg) in rows {
        let Some(card) = msg.get("card").and_then(Value::as_object) else {
            continue;
        };
        if truthy(card.get("outboundRequest"))
            || truthy(card.get("quotaSwitch"))
            || truthy(card.get("teamMemoryRequest"))
            || truthy(card.get("autoApplied"))
            || !is_persistent_question_card(Some(card))
        {
            continue;
        }
        let bot_id = msg
            .get("from")
            .and_then(Value::as_object)
            .and_then(|f| get_str(f, "botId"))
            .unwrap_or(&owner_bot_id);
        let key = format!("question:{thread_id}");
        if let Some(req_id) = get_str(card, "requestId") {
            if let Some(earlier) = asked_in.get(req_id)
                && earlier != &key
            {
                items.remove(earlier);
            }
            asked_in.insert(req_id.to_owned(), key.clone());
        }
        let at = msg.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let item = json!({
            "kind": "question",
            "id": get_str(&msg, "id").unwrap_or(""),
            "at": msg.get("at").cloned().unwrap_or(json!(0)),
            "botId": bot_id,
            "threadId": thread_id,
            "text": question_text(card),
        });
        match items.get(&key) {
            Some((prev_at, _)) if at < *prev_at => {}
            _ => {
                items.insert(key, (at, item));
            }
        }
    }
    let mut out: Vec<(f64, Value)> = items.into_values().collect();
    out.sort_by(|a, b| b.0.total_cmp(&a.0));
    Ok(out.into_iter().map(|(_, v)| v).collect())
}

fn needs_you_route(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    if request.method != "GET" {
        return refuse(405, "method not allowed");
    }
    let mut store = app.store();
    let now = now_ms();
    match compute_needs_you(&mut store, &request.viewer, request.is_admin, now) {
        Ok(items) => json_answer(200, json!({ "items": items })),
        Err(answer) => answer,
    }
}

fn starter_from_sender(msg: &Obj) -> Option<&'static str> {
    if get_str(msg, "role") != Some("user") {
        return None;
    }
    if truthy(msg.get("peerAsk")) {
        return Some("bot");
    }
    if get_str(msg, "via") == Some("api") {
        return Some("api");
    }
    if truthy(msg.get("relayed")) {
        return Some("relay");
    }
    Some("person")
}

fn today_route(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    if request.method != "GET" {
        return refuse(405, "method not allowed");
    }
    let requested_since = match param(request.query, "since") {
        None => f64::NAN,
        Some(raw) => auth_rs::js::to_number(&raw),
    };
    if !requested_since.is_finite() {
        return refuse(400, "since must be a time in milliseconds");
    }
    let (routine_count, has_runs) = has_routines_or_runs(app.data_dir());
    if has_runs {
        return Answer::NotPorted("routine runs in GET /api/today are not ported".to_owned());
    }
    let now = now_ms();
    let now_f = now as f64;
    let since_f = now_f.min(requested_since.max((now - TODAY_MAX_WINDOW_MS) as f64));
    let mut store = app.store();
    let needs_you = match compute_needs_you(&mut store, &request.viewer, request.is_admin, now) {
        Ok(items) => items,
        Err(answer) => return answer,
    };

    let visible = VisibleSet::new(&store.bots, request.viewer.clone());
    let bot_threads = all_bot_threads(&store);
    let mut lines: Vec<(f64, Value)> = Vec::new();
    for (owner_bot_id, thread_id) in &bot_threads {
        if !visible.thread(thread_id, &store.bots) {
            continue;
        }
        let msgs = match store.messages_for(thread_id) {
            Ok(msgs) => msgs.clone(),
            Err(error) => return failed(error),
        };
        let by_id: HashMap<&str, &Obj> = msgs
            .iter()
            .filter_map(|m| Some((get_str(m, "id")?, m)))
            .collect();
        for msg in &msgs {
            let at = msg.get("at").and_then(Value::as_f64).unwrap_or(-1.0);
            if at < since_f || at > now_f {
                continue;
            }
            match get_str(msg, "kind") {
                Some("digest") => {
                    let Some(digest) = msg.get("digest").and_then(Value::as_object) else {
                        continue;
                    };
                    let bot_id = get_str(digest, "botId")
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            msg.get("from")
                                .and_then(Value::as_object)
                                .and_then(|f| get_str(f, "botId"))
                        })
                        .unwrap_or(owner_bot_id);
                    let reply = get_str(digest, "reply").unwrap_or("");
                    let ok = msg.get("turnSucceeded") != Some(&Value::Bool(false));
                    let mut line = Obj::new();
                    line.insert("id".into(), json!(get_str(msg, "id").unwrap_or("")));
                    line.insert("at".into(), msg.get("at").cloned().unwrap_or(json!(0)));
                    line.insert("botId".into(), json!(bot_id));
                    line.insert("threadId".into(), json!(thread_id));
                    line.insert("title".into(), json!(plain_title(reply)));
                    line.insert("ok".into(), Value::Bool(ok));
                    line.insert("outcomes".into(), json!({}));
                    if let Some(req_id) = get_str(msg, "requestMessageId")
                        && let Some(sender_msg) = by_id.get(req_id)
                        && let Some(started_by) = starter_from_sender(sender_msg)
                    {
                        line.insert("startedBy".into(), json!(started_by));
                    }
                    lines.push((at, Value::Object(line)));
                }
                Some("activity") => {
                    if let Some(tool) = msg.get("tool").and_then(Value::as_object)
                        && truthy(tool.get("name"))
                    {
                        return Answer::NotPorted(
                            "tool outcome classification in GET /api/today is not ported"
                                .to_owned(),
                        );
                    }
                }
                _ => {}
            }
        }
    }
    lines.sort_by(|a, b| b.0.total_cmp(&a.0));
    let total = lines.len();
    let shown: Vec<Value> = lines
        .into_iter()
        .take(TODAY_MAX_LINES)
        .map(|(_, v)| v)
        .collect();
    let more_lines = total.saturating_sub(shown.len());
    let since_val =
        if since_f.fract() == 0.0 && since_f >= i64::MIN as f64 && since_f <= i64::MAX as f64 {
            json!(since_f as i64)
        } else {
            json!(since_f)
        };
    json_answer(
        200,
        json!({
            "since": since_val,
            "until": now,
            "tiles": [],
            "minutesSaved": 0,
            "routines": { "ok": 0, "failed": 0 },
            "needsYou": needs_you,
            "lines": shown,
            "moreLines": more_lines,
            "routineCount": routine_count,
        }),
    )
}
