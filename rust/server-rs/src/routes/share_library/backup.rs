//! Portable team backup export and import (`shared/team-backup.ts`, `server/team-backup.ts`,
//! `server/team-backup-words.ts`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::js::{Obj, get_str, now_ms, trim, truthy, utf16_len};
use crate::memory_store::read_memory_doc;
use crate::notices::{chat_notice, chat_notice_template};
use crate::redact::redact_secrets_in_text;
use crate::store::{Store, write_atomic_mode};
use crate::turn::App;
use crate::visibility::VisibleSet;
use crate::workspace::{
    ensure_workspace, list_memory_logs, list_memory_topics, read_memory_topic, workspace_dir,
};

use super::package::{MAUS_COLOR_NAMES, SOUL_MAX_BYTES, bot_body_id, take_import_name};

pub(super) const MAX_TEAM_BACKUP_BYTES: usize = 50 * 1024 * 1024;

const GOAL_CODES: &[&str] = &[
    "chat.notice.exportedGoal.working",
    "chat.notice.exportedGoal.completed",
    "chat.notice.exportedGoal.needs-input",
    "chat.notice.exportedGoal.blocked",
    "chat.notice.exportedGoal.limit-reached",
    "chat.notice.exportedGoal.paused",
    "chat.notice.exportedGoal.stopped",
    "chat.notice.exportedGoal.failed",
];

fn goal_line(code: &str, before: &str, content: &str) -> (String, String, Value) {
    let b = redact_secrets_in_text(before);
    let c = redact_secrets_in_text(content);
    let mut params = Obj::new();
    params.insert("before".into(), json!(b));
    params.insert("content".into(), json!(c));
    let text = chat_notice(code, Some(&params));
    (text, code.to_owned(), json!({ "before": b, "content": c }))
}

fn exported_goal_words(
    message: &Obj,
    text: &str,
    before: &str,
    after: Option<&str>,
) -> (String, Option<String>, Option<Value>) {
    let Some(run) = message.get("goalRun").and_then(Value::as_object) else {
        return (text.to_owned(), None, None);
    };
    if get_str(message, "role") != Some("bot") {
        return (text.to_owned(), None, None);
    }
    let status = get_str(run, "status").unwrap_or("");
    let code = format!("chat.notice.exportedGoal.{status}");
    if chat_notice_template(&code).is_none() {
        return (text.to_owned(), None, None);
    }
    let words: String = [get_str(run, "goal"), get_str(run, "detail")]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let content = match after {
        Some(a) => a.to_owned(),
        None if !words.is_empty() => format!("\n{words}"),
        None => String::new(),
    };
    let mut probe = Obj::new();
    probe.insert("before".into(), json!(before));
    probe.insert("content".into(), json!(content));
    if chat_notice(&code, Some(&probe)) != text {
        return (text.to_owned(), None, None);
    }
    let (rendered, c, p) = goal_line(&code, before, &content);
    (rendered, Some(c), Some(p))
}

fn restored_goal_words(message: &Obj) -> Option<(String, String, Value)> {
    if get_str(message, "role") != Some("bot") {
        return None;
    }
    let text = get_str(message, "text")?;
    let code = get_str(message, "textCode")?;
    if !GOAL_CODES.contains(&code) {
        return None;
    }
    let params = message.get("textParams")?.as_object()?;
    let before = get_str(params, "before")?;
    let content = get_str(params, "content")?;
    if utf16_len(text) > 2_000_000
        || utf16_len(before) > 2_000_000
        || utf16_len(content) > 2_000_000
    {
        return None;
    }
    let mut probe = Obj::new();
    probe.insert("before".into(), json!(before));
    probe.insert("content".into(), json!(content));
    if chat_notice(code, Some(&probe)) != text {
        return None;
    }
    Some(goal_line(code, before, content))
}

fn message_text(message: &Obj) -> (String, Option<String>, Option<Value>) {
    let mut parts: Vec<String> = vec![get_str(message, "text").unwrap_or("").to_owned()];
    if let Some(card) = message.get("card").and_then(Value::as_object) {
        parts.push(get_str(card, "title").unwrap_or("").to_owned());
        parts.push(get_str(card, "subtitle").unwrap_or("").to_owned());
        if let Some(opts) = card.get("options").and_then(Value::as_array) {
            for o in opts.iter().filter_map(Value::as_str) {
                parts.push(o.to_owned());
            }
        }
        parts.push(get_str(card, "answered").unwrap_or("").to_owned());
    }
    if let Some(tool) = message.get("tool").and_then(Value::as_object) {
        let name = get_str(tool, "name").unwrap_or("");
        let failed = tool.get("ok").and_then(Value::as_bool) == Some(false);
        parts.push(format!("[{name}{}]", if failed { ": failed" } else { "" }));
    }
    match get_str(message, "kind") {
        Some("connector") => parts.push("[Connection card — reconnect in Settings]".to_owned()),
        Some("secret") => parts.push("[Secret request — not restored]".to_owned()),
        Some("signin") => parts.push("[Sign-in request — not restored]".to_owned()),
        _ => {}
    }
    if let Some(rr) = message.get("routineRun").and_then(Value::as_object) {
        parts.push(format!(
            "[Routine: {} — {}]",
            get_str(rr, "routineName").unwrap_or(""),
            get_str(rr, "status").unwrap_or("")
        ));
        parts.push(get_str(rr, "summary").unwrap_or("").to_owned());
        parts.push(get_str(rr, "error").unwrap_or("").to_owned());
    }
    let goal_part = parts.len();
    if let Some(gr) = message.get("goalRun").and_then(Value::as_object) {
        parts.push(format!("[Goal: {}]", get_str(gr, "status").unwrap_or("")));
        parts.push(get_str(gr, "goal").unwrap_or("").to_owned());
        parts.push(get_str(gr, "detail").unwrap_or("").to_owned());
    }
    let has_attachments = message
        .get("attachments")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if get_str(message, "kind") == Some("screen") || has_attachments {
        parts.push("[Image or attachment — file not included in this backup]".to_owned());
    }
    let text = parts
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    if message.get("goalRun").is_none() {
        let mut probe = message.clone();
        probe.insert("text".into(), json!(text));
        if let Some((t, c, p)) = restored_goal_words(&probe) {
            return (t, Some(c), Some(p));
        }
        return (text, None, None);
    }
    let before_joined = parts[..goal_part]
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let after_joined = parts[goal_part + 1..]
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let before = if before_joined.is_empty() {
        String::new()
    } else {
        format!("{before_joined}\n")
    };
    let after = if after_joined.is_empty() {
        String::new()
    } else {
        format!("\n{after_joined}")
    };
    exported_goal_words(message, &text, &before, Some(&after))
}

fn memory_for(data_dir: &Path, bot_id: &str) -> Option<Value> {
    let file = read_memory_doc(data_dir, bot_id, "MEMORY.md")
        .ok()
        .map(|d| redact_secrets_in_text(&d.text))
        .unwrap_or_default();
    let topics: Vec<Value> = list_memory_topics(data_dir, bot_id)
        .into_iter()
        .filter_map(|topic| {
            let text = read_memory_topic(data_dir, bot_id, &topic.name)?;
            Some(json!({ "name": topic.name, "text": redact_secrets_in_text(&text) }))
        })
        .collect();
    let logs: Vec<Value> = list_memory_logs(data_dir, bot_id)
        .into_iter()
        .filter_map(|name| {
            let path = workspace_dir(data_dir, bot_id)
                .join("memory")
                .join("log")
                .join(&name);
            let text = fs::read_to_string(&path).ok()?;
            Some(json!({ "name": name, "text": redact_secrets_in_text(&text) }))
        })
        .collect();
    if file.is_empty() && topics.is_empty() && logs.is_empty() {
        return None;
    }
    Some(json!({ "file": file, "topics": topics, "logs": logs }))
}

fn restore_memory(data_dir: &Path, bot_id: &str, memory: &Obj) -> Result<(), String> {
    ensure_workspace(data_dir, bot_id, None)?;
    let root = workspace_dir(data_dir, bot_id);
    if let Some(file) = get_str(memory, "file")
        && !file.is_empty()
    {
        write_atomic_mode(&root.join("MEMORY.md"), file, 0o600)?;
    }
    if let Some(topics) = memory.get("topics").and_then(Value::as_array) {
        for topic in topics {
            if let (Some(name), Some(text)) = (
                topic.get("name").and_then(Value::as_str),
                topic.get("text").and_then(Value::as_str),
            ) {
                write_atomic_mode(&root.join("memory").join(name), text, 0o600)?;
            }
        }
    }
    if let Some(logs) = memory.get("logs").and_then(Value::as_array) {
        for log in logs {
            if let (Some(name), Some(text)) = (
                log.get("name").and_then(Value::as_str),
                log.get("text").and_then(Value::as_str),
            ) {
                write_atomic_mode(&root.join("memory").join("log").join(name), text, 0o600)?;
            }
        }
    }
    Ok(())
}

fn read_routines_from_disk(data_dir: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(data_dir.join("routines.json")) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    if let Some(arr) = val.as_array() {
        arr.clone()
    } else if let Some(arr) = val.get("routines").and_then(Value::as_array) {
        arr.clone()
    } else {
        Vec::new()
    }
}

/// `createTeamBackup` (`server/team-backup.ts:56-141`).
pub(super) fn create_team_backup(
    app: &App,
    store: &mut Store,
    name: &str,
    visible: &VisibleSet,
) -> Result<Value, String> {
    let data_dir = app.data_dir();
    let bots_snapshot: Vec<Obj> = store.bots.clone();
    let mut warnings: Vec<String> = Vec::new();
    let mut exported_bots: Vec<Value> = Vec::new();
    let mut bot_ids: HashSet<String> = HashSet::new();

    for bot in &bots_snapshot {
        let bot_id = get_str(bot, "id").unwrap_or("").to_owned();
        if !visible.bot(bot) {
            continue;
        }
        let raw_tasks: Vec<Obj> = bot
            .get("tasks")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_else(|| {
                let mut t = Obj::new();
                t.insert(
                    "threadId".into(),
                    json!(get_str(bot, "threadId").unwrap_or("")),
                );
                t.insert("title".into(), json!("Conversation"));
                t.insert(
                    "createdAt".into(),
                    bot.get("createdAt").cloned().unwrap_or_else(|| json!(0)),
                );
                vec![t]
            });

        let mut tasks_out: Vec<Value> = Vec::new();
        for task in raw_tasks {
            let tid = get_str(&task, "threadId").unwrap_or("").to_owned();
            if !visible.thread(&tid, &bots_snapshot) {
                continue;
            }
            let active_leaf = store.active_leaf(&tid)?;
            let msgs_raw = store.messages_for(&tid)?.clone();
            let msgs_out: Vec<Value> = msgs_raw
                .iter()
                .map(|m| {
                    let (text, text_code, text_params) = message_text(m);
                    let mut mo = Map::new();
                    mo.insert("id".into(), json!(get_str(m, "id").unwrap_or("")));
                    mo.insert("role".into(), json!(get_str(m, "role").unwrap_or("user")));
                    mo.insert("text".into(), json!(text));
                    if let Some(c) = text_code {
                        mo.insert("textCode".into(), json!(c));
                    }
                    if let Some(p) = text_params {
                        mo.insert("textParams".into(), p);
                    }
                    mo.insert(
                        "at".into(),
                        m.get("at").cloned().unwrap_or_else(|| json!(0)),
                    );
                    mo.insert(
                        "parentId".into(),
                        m.get("parentId").cloned().unwrap_or(Value::Null),
                    );
                    if let Some(rt) = m.get("replyToId").filter(|v| v.is_string()) {
                        mo.insert("replyToId".into(), rt.clone());
                    }
                    if let Some(from) = m.get("from").filter(|v| v.is_object()) {
                        mo.insert("from".into(), from.clone());
                    }
                    if let Some(pp) = m.get("peerPost").filter(|v| v.is_object()) {
                        mo.insert("peerPost".into(), pp.clone());
                    }
                    if m.get("serverCard").and_then(Value::as_bool) == Some(true) {
                        mo.insert("serverCard".into(), Value::Bool(true));
                    }
                    Value::Object(mo)
                })
                .collect();

            let mut to = Map::new();
            to.insert("key".into(), json!(tid));
            to.insert("title".into(), json!(get_str(&task, "title").unwrap_or("")));
            to.insert(
                "createdAt".into(),
                task.get("createdAt").cloned().unwrap_or_else(|| json!(0)),
            );
            if truthy(task.get("titleFromFirstMessage")) {
                to.insert("titleFromFirstMessage".into(), Value::Bool(true));
            }
            if truthy(task.get("outside")) {
                to.insert("outside".into(), Value::Bool(true));
            }
            if let Some(ob) = task.get("openedBy").and_then(Value::as_object) {
                let mut o = Map::new();
                if let Some(v) = ob.get("botId") {
                    o.insert("botId".into(), v.clone());
                }
                if let Some(v) = ob.get("name") {
                    o.insert("name".into(), v.clone());
                }
                if let Some(v) = ob.get("at") {
                    o.insert("at".into(), v.clone());
                }
                if let Some(v) = ob.get("kind").filter(|v| v.is_string()) {
                    o.insert("kind".into(), v.clone());
                }
                to.insert("openedBy".into(), Value::Object(o));
            }
            if let Some(cb) = task.get("closedBy").and_then(Value::as_object) {
                let mut c = Map::new();
                if let Some(v) = cb.get("botId") {
                    c.insert("botId".into(), v.clone());
                }
                if let Some(v) = cb.get("name") {
                    c.insert("name".into(), v.clone());
                }
                if let Some(v) = cb.get("at") {
                    c.insert("at".into(), v.clone());
                }
                to.insert("closedBy".into(), Value::Object(c));
            }
            if task.get("pinned").and_then(Value::as_bool) == Some(true) {
                to.insert("pinned".into(), Value::Bool(true));
            }
            if let Some(tm) = task.get("turnTimeoutMinutes").filter(|v| v.is_number()) {
                to.insert("turnTimeoutMinutes".into(), tm.clone());
            }
            to.insert(
                "activeLeafId".into(),
                active_leaf.map(Value::String).unwrap_or(Value::Null),
            );
            to.insert("messages".into(), Value::Array(msgs_out));
            tasks_out.push(Value::Object(to));
        }

        if tasks_out.is_empty() {
            continue;
        }
        bot_ids.insert(bot_id.clone());

        let bot_thread_id = get_str(bot, "threadId").unwrap_or("");
        let active_task = if tasks_out
            .iter()
            .any(|t| t.get("key").and_then(Value::as_str) == Some(bot_thread_id))
        {
            bot_thread_id.to_owned()
        } else {
            tasks_out[0]
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or(bot_thread_id)
                .to_owned()
        };

        let mut bo = Map::new();
        bo.insert("key".into(), json!(bot_id));
        bo.insert("name".into(), json!(get_str(bot, "name").unwrap_or("")));
        if let Some(sec) = get_str(bot, "section") {
            bo.insert("section".into(), json!(sec));
        }
        bo.insert("activeTask".into(), json!(active_task));
        bo.insert("tasks".into(), Value::Array(tasks_out));
        bo.insert("title".into(), json!(get_str(bot, "title").unwrap_or("")));
        bo.insert(
            "description".into(),
            json!(get_str(bot, "description").unwrap_or("")),
        );
        if let Some(soul) = get_str(bot, "soul") {
            bo.insert("soul".into(), json!(soul));
        }
        bo.insert(
            "color".into(),
            json!(get_str(bot, "color").unwrap_or("cyan")),
        );
        if let Some(expr) = get_str(bot, "mascotExpression") {
            bo.insert("mascotExpression".into(), json!(expr));
        }
        if let Some(body) = get_str(bot, "mascotBody") {
            bo.insert("mascotBody".into(), json!(body));
        }
        if let Some(face) = get_str(bot, "mascotFaceColor") {
            bo.insert("mascotFaceColor".into(), json!(face));
        }
        bo.insert(
            "chiefOfStaff".into(),
            Value::Bool(truthy(bot.get("chiefOfStaff"))),
        );
        bo.insert("hidden".into(), Value::Bool(truthy(bot.get("hidden"))));
        bo.insert(
            "playbooks".into(),
            bot.get("playbooks")
                .filter(|v| v.is_array())
                .cloned()
                .unwrap_or_else(|| json!([])),
        );
        if let Some(ct) = bot.get("connectorTools").filter(|v| v.is_object()) {
            bo.insert("connectorTools".into(), ct.clone());
        }
        if let Some(ts) = bot.get("toolScope").filter(|v| !v.is_null()) {
            bo.insert("toolScope".into(), ts.clone());
        }
        if bot.get("helperModel").and_then(Value::as_bool) == Some(false) {
            bo.insert("helperModel".into(), Value::Bool(false));
        }
        if let Some(mem) = memory_for(data_dir, &bot_id) {
            bo.insert("memory".into(), mem);
        }
        exported_bots.push(Value::Object(bo));
    }

    let raw_routines = read_routines_from_disk(data_dir);
    let mut routines_out = Vec::new();
    for r in raw_routines {
        let Some(robj) = r.as_object() else {
            continue;
        };
        let rbot = get_str(robj, "botId").unwrap_or("");
        let rtarget = get_str(robj, "target").unwrap_or("bot");
        let rgroup = get_str(robj, "groupId");
        let valid = bot_ids.contains(rbot) && (rtarget != "room-goal" || rgroup.is_none());
        if !valid {
            warnings.push(format!(
                "Routine “{}” is not included because its bot, room or coordinator was deleted.",
                get_str(robj, "name").unwrap_or("")
            ));
            continue;
        }
        let mut ro = Map::new();
        for k in [
            "name",
            "prompt",
            "target",
            "botId",
            "groupId",
            "runOn",
            "schedule",
            "durationMinutes",
            "timeoutMinutes",
            "checks",
            "access",
            "deliver",
        ] {
            if let Some(v) = robj.get(k)
                && !v.is_null()
            {
                ro.insert(k.into(), v.clone());
            }
        }
        routines_out.push(Value::Object(ro));
    }

    let raw = json!({
        "format": "openmaus.backup",
        "version": 1,
        "name": name,
        "exportedAt": now_ms(),
        "warnings": warnings,
        "bots": exported_bots,
        "groups": [],
        "routines": routines_out,
    });
    let document = parse_team_backup(&raw)?;
    let encoded = serde_json::to_string(&document).map_err(|e| e.to_string())?;
    if encoded.len() > MAX_TEAM_BACKUP_BYTES {
        return Err(
            "This backup exceeds the 50 MB portable-backup limit. Nothing was exported or changed."
                .to_owned(),
        );
    }
    Ok(document)
}

// ---- `parseTeamBackup` (`shared/team-backup.ts`) --------------------------------------------

fn zod_received(val: Option<&Value>) -> &'static str {
    match val {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn b_expected(path: &str, expected: &str, got: Option<&Value>) -> String {
    b_err(
        path,
        &format!(
            "Invalid input: expected {expected}, received {}",
            zod_received(got)
        ),
    )
}

fn b_err(path: &str, msg: &str) -> String {
    format!("Invalid backup: {path}: {msg}")
}

fn b_key(val: Option<&Value>, path: &str) -> Result<String, String> {
    let Some(s) = val.and_then(Value::as_str) else {
        return Err(b_expected(path, "string", val));
    };
    let len = utf16_len(s);
    if len == 0 || len > 200 {
        return Err(b_err(path, "must be 1 to 200 characters"));
    }
    Ok(s.to_owned())
}

fn b_name(val: Option<&Value>, path: &str) -> Result<String, String> {
    let Some(s) = val.and_then(Value::as_str) else {
        return Err(b_expected(path, "string", val));
    };
    let t = trim(s);
    let len = utf16_len(t);
    if len == 0 || len > 200 {
        return Err(b_err(path, "must be 1 to 200 characters"));
    }
    Ok(t.to_owned())
}

fn b_ts(val: Option<&Value>, path: &str) -> Result<Value, String> {
    let Some(v) = val else {
        return Err(b_expected(path, "number", val));
    };
    let Some(f) = v.as_f64() else {
        return Err(b_expected(path, "number", val));
    };
    if !f.is_finite() || f < 0.0 {
        return Err(b_err(path, "must be non-negative finite number"));
    }
    Ok(v.clone())
}

fn parse_backup_tasks(arr: &[Value], owner_path: &str) -> Result<Vec<Value>, String> {
    if arr.is_empty() || arr.len() > 10_000 {
        return Err(b_err(&format!("{owner_path}.tasks"), "invalid task list"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (ti, tv) in arr.iter().enumerate() {
        let tp = format!("{owner_path}.tasks.{ti}");
        let Some(tobj) = tv.as_object() else {
            return Err(b_err(&tp, "expected object"));
        };
        let key = b_key(tobj.get("key"), &format!("{tp}.key"))?;
        let Some(title) = tobj.get("title").and_then(Value::as_str) else {
            return Err(b_err(&format!("{tp}.title"), "expected string"));
        };
        if utf16_len(title) > 2_000 {
            return Err(b_err(&format!("{tp}.title"), "too long"));
        }
        let created_at = b_ts(tobj.get("createdAt"), &format!("{tp}.createdAt"))?;
        let active_leaf = match tobj.get("activeLeafId") {
            Some(Value::Null) => Value::Null,
            Some(v) => Value::String(b_key(Some(v), &format!("{tp}.activeLeafId"))?),
            None => return Err(b_err(&format!("{tp}.activeLeafId"), "required")),
        };
        let Some(msgs_arr) = tobj.get("messages").and_then(Value::as_array) else {
            return Err(b_err(&format!("{tp}.messages"), "expected array"));
        };
        if msgs_arr.len() > 100_000 {
            return Err(b_err(&format!("{tp}.messages"), "too many messages"));
        }
        let mut msgs = Vec::with_capacity(msgs_arr.len());
        for (mi, mv) in msgs_arr.iter().enumerate() {
            let mp = format!("{tp}.messages.{mi}");
            let Some(mobj) = mv.as_object() else {
                return Err(b_err(&mp, "expected object"));
            };
            let id = b_key(mobj.get("id"), &format!("{mp}.id"))?;
            let role = mobj.get("role").and_then(Value::as_str).unwrap_or("");
            if !matches!(role, "bot" | "user") {
                return Err(b_err(
                    &format!("{mp}.role"),
                    "Invalid option: expected one of \"bot\"|\"user\"",
                ));
            }
            let Some(text) = mobj.get("text").and_then(Value::as_str) else {
                return Err(b_err(&format!("{mp}.text"), "expected string"));
            };
            if utf16_len(text) > 2_000_000 {
                return Err(b_err(&format!("{mp}.text"), "too long"));
            }
            let at = b_ts(mobj.get("at"), &format!("{mp}.at"))?;
            let parent_id = match mobj.get("parentId") {
                Some(Value::Null) => Value::Null,
                Some(v) => Value::String(b_key(Some(v), &format!("{mp}.parentId"))?),
                None => return Err(b_err(&format!("{mp}.parentId"), "required")),
            };
            let mut mout = Map::new();
            mout.insert("id".into(), json!(id));
            mout.insert("role".into(), json!(role));
            mout.insert("text".into(), json!(text));
            if let Some(tc) = mobj.get("textCode") {
                let s = tc.as_str().unwrap_or("");
                if !GOAL_CODES.contains(&s) {
                    return Err(b_err(&format!("{mp}.textCode"), "invalid textCode"));
                }
                mout.insert("textCode".into(), json!(s));
            }
            if let Some(tp_val) = mobj.get("textParams") {
                let Some(tp_obj) = tp_val.as_object() else {
                    return Err(b_err(&format!("{mp}.textParams"), "expected object"));
                };
                let Some(b) = tp_obj.get("before").and_then(Value::as_str) else {
                    return Err(b_err(&format!("{mp}.textParams.before"), "expected string"));
                };
                let Some(c) = tp_obj.get("content").and_then(Value::as_str) else {
                    return Err(b_err(
                        &format!("{mp}.textParams.content"),
                        "expected string",
                    ));
                };
                if utf16_len(b) > 2_000_000 || utf16_len(c) > 2_000_000 {
                    return Err(b_err(&format!("{mp}.textParams"), "too long"));
                }
                mout.insert("textParams".into(), json!({ "before": b, "content": c }));
            }
            mout.insert("at".into(), at);
            mout.insert("parentId".into(), parent_id);
            if let Some(rt) = mobj.get("replyToId") {
                mout.insert(
                    "replyToId".into(),
                    Value::String(b_key(Some(rt), &format!("{mp}.replyToId"))?),
                );
            }
            if let Some(fv) = mobj.get("from") {
                let Some(fobj) = fv.as_object() else {
                    return Err(b_err(&format!("{mp}.from"), "expected object"));
                };
                let fbid = b_key(fobj.get("botId"), &format!("{mp}.from.botId"))?;
                let fname = b_name(fobj.get("name"), &format!("{mp}.from.name"))?;
                let Some(fcolor) = fobj.get("color").and_then(Value::as_str) else {
                    return Err(b_err(&format!("{mp}.from.color"), "expected string"));
                };
                if utf16_len(fcolor) > 40 {
                    return Err(b_err(&format!("{mp}.from.color"), "too long"));
                }
                mout.insert(
                    "from".into(),
                    json!({ "botId": fbid, "name": fname, "color": fcolor }),
                );
            }
            if let Some(pp) = mobj.get("peerPost") {
                let Some(pobj) = pp.as_object() else {
                    return Err(b_err(&format!("{mp}.peerPost"), "expected object"));
                };
                let mut po = Map::new();
                if let Some(u) = pobj.get("unattended") {
                    let Some(b) = u.as_bool() else {
                        return Err(b_err(
                            &format!("{mp}.peerPost.unattended"),
                            "expected boolean",
                        ));
                    };
                    po.insert("unattended".into(), Value::Bool(b));
                }
                mout.insert("peerPost".into(), Value::Object(po));
            }
            if let Some(sc) = mobj.get("serverCard") {
                if sc.as_bool() != Some(true) {
                    return Err(b_err(&format!("{mp}.serverCard"), "must be true"));
                }
                mout.insert("serverCard".into(), Value::Bool(true));
            }
            msgs.push(Value::Object(mout));
        }

        let mut tout = Map::new();
        tout.insert("key".into(), json!(key));
        tout.insert("title".into(), json!(title));
        tout.insert("createdAt".into(), created_at);
        if let Some(v) = tobj.get("titleFromFirstMessage") {
            if v.as_bool() != Some(true) {
                return Err(b_err(
                    &format!("{tp}.titleFromFirstMessage"),
                    "must be true",
                ));
            }
            tout.insert("titleFromFirstMessage".into(), Value::Bool(true));
        }
        if let Some(v) = tobj.get("outside") {
            if v.as_bool() != Some(true) {
                return Err(b_err(&format!("{tp}.outside"), "must be true"));
            }
            tout.insert("outside".into(), Value::Bool(true));
        }
        if let Some(obv) = tobj.get("openedBy") {
            let Some(ob) = obv.as_object() else {
                return Err(b_err(&format!("{tp}.openedBy"), "expected object"));
            };
            let bid = b_key(ob.get("botId"), &format!("{tp}.openedBy.botId"))?;
            let bn = b_name(ob.get("name"), &format!("{tp}.openedBy.name"))?;
            let at = b_ts(ob.get("at"), &format!("{tp}.openedBy.at"))?;
            let mut o = Map::new();
            o.insert("botId".into(), json!(bid));
            o.insert("name".into(), json!(bn));
            o.insert("at".into(), at);
            if let Some(kv) = ob.get("kind") {
                let s = kv.as_str().unwrap_or("");
                if !matches!(s, "pair" | "work") {
                    return Err(b_err(&format!("{tp}.openedBy.kind"), "invalid kind"));
                }
                o.insert("kind".into(), json!(s));
            }
            tout.insert("openedBy".into(), Value::Object(o));
        }
        if let Some(cbv) = tobj.get("closedBy") {
            let Some(cb) = cbv.as_object() else {
                return Err(b_err(&format!("{tp}.closedBy"), "expected object"));
            };
            let bid = b_key(cb.get("botId"), &format!("{tp}.closedBy.botId"))?;
            let bn = b_name(cb.get("name"), &format!("{tp}.closedBy.name"))?;
            let at = b_ts(cb.get("at"), &format!("{tp}.closedBy.at"))?;
            tout.insert(
                "closedBy".into(),
                json!({ "botId": bid, "name": bn, "at": at }),
            );
        }
        if let Some(pv) = tobj.get("pinned") {
            if pv.as_bool() != Some(true) {
                return Err(b_err(&format!("{tp}.pinned"), "must be true"));
            }
            tout.insert("pinned".into(), Value::Bool(true));
        }
        if let Some(tmv) = tobj.get("turnTimeoutMinutes") {
            let Some(n) = tmv.as_i64() else {
                return Err(b_err(
                    &format!("{tp}.turnTimeoutMinutes"),
                    "expected integer",
                ));
            };
            if !(1..=1440).contains(&n) {
                return Err(b_err(
                    &format!("{tp}.turnTimeoutMinutes"),
                    "must be between 1 and 1440",
                ));
            }
            tout.insert("turnTimeoutMinutes".into(), json!(n));
        }
        tout.insert("activeLeafId".into(), active_leaf);
        tout.insert("messages".into(), Value::Array(msgs));
        out.push(Value::Object(tout));
    }
    Ok(out)
}

pub(super) fn parse_team_backup(input: &Value) -> Result<Value, String> {
    static TOPIC_RE: OnceLock<Regex> = OnceLock::new();
    static LOG_RE: OnceLock<Regex> = OnceLock::new();
    static CONN_SLUG: OnceLock<Regex> = OnceLock::new();
    static CONN_TOOL: OnceLock<Regex> = OnceLock::new();
    static CLOCK_RE: OnceLock<Regex> = OnceLock::new();
    let topic_re = TOPIC_RE.get_or_init(|| Regex::new(r"^[\w][\w .-]{0,199}\.md$").expect("top"));
    let log_re = LOG_RE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}\.md$").expect("log"));
    let conn_slug =
        CONN_SLUG.get_or_init(|| Regex::new(r"^[a-z0-9_][a-z0-9_-]{0,63}$").expect("cs"));
    let conn_tool = CONN_TOOL.get_or_init(|| Regex::new(r"^[A-Za-z0-9_.:-]{1,128}$").expect("ct"));
    let clock_re = CLOCK_RE.get_or_init(|| Regex::new(r"^([01]\d|2[0-3]):[0-5]\d$").expect("clk"));

    let Some(root) = input.as_object() else {
        return Err(b_err("file", "expected object"));
    };
    if root.get("format").and_then(Value::as_str) != Some("openmaus.backup") {
        return Err(b_err("format", "expected \"openmaus.backup\""));
    }
    if root.get("version").and_then(Value::as_i64) != Some(1) {
        return Err(b_err("version", "expected 1"));
    }
    let name = b_name(root.get("name"), "name")?;
    let exported_at = b_ts(root.get("exportedAt"), "exportedAt")?;
    let warnings: Vec<Value> = match root.get("warnings") {
        None => Vec::new(),
        Some(Value::Array(arr)) if arr.len() <= 4_000 => {
            let mut w = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                let Some(s) = item.as_str() else {
                    return Err(b_err(&format!("warnings.{i}"), "expected string"));
                };
                if utf16_len(s) > 2_000 {
                    return Err(b_err(&format!("warnings.{i}"), "too long"));
                }
                w.push(Value::String(s.to_owned()));
            }
            w
        }
        _ => return Err(b_err("warnings", "invalid warnings array")),
    };

    let Some(bots_arr) = root.get("bots").and_then(Value::as_array) else {
        return Err(b_err("bots", "expected array"));
    };
    if bots_arr.is_empty() || bots_arr.len() > 200 {
        return Err(b_err("bots", "must contain 1 to 200 bots"));
    }
    let mut bots_out = Vec::with_capacity(bots_arr.len());
    for (bi, bv) in bots_arr.iter().enumerate() {
        let bp = format!("bots.{bi}");
        let Some(bobj) = bv.as_object() else {
            return Err(b_err(&bp, "expected object"));
        };
        let key = b_key(bobj.get("key"), &format!("{bp}.key"))?;
        let bname = b_name(bobj.get("name"), &format!("{bp}.name"))?;
        let section = match bobj.get("section") {
            None => None,
            Some(Value::String(s)) if utf16_len(s) <= 200 => Some(s.clone()),
            _ => return Err(b_err(&format!("{bp}.section"), "invalid section")),
        };
        let active_task = b_key(bobj.get("activeTask"), &format!("{bp}.activeTask"))?;
        let Some(tasks_arr) = bobj.get("tasks").and_then(Value::as_array) else {
            return Err(b_err(&format!("{bp}.tasks"), "expected array"));
        };
        let tasks = parse_backup_tasks(tasks_arr, &bp)?;
        let Some(title) = bobj.get("title").and_then(Value::as_str) else {
            return Err(b_err(&format!("{bp}.title"), "expected string"));
        };
        if utf16_len(title) > 2_000 {
            return Err(b_err(&format!("{bp}.title"), "too long"));
        }
        let Some(desc) = bobj.get("description").and_then(Value::as_str) else {
            return Err(b_err(&format!("{bp}.description"), "expected string"));
        };
        if utf16_len(desc) > 200_000 {
            return Err(b_err(&format!("{bp}.description"), "too long"));
        }
        let soul = match bobj.get("soul") {
            None => None,
            Some(Value::String(s)) => {
                if s.len() > SOUL_MAX_BYTES {
                    return Err(b_err(
                        &format!("{bp}.soul"),
                        "standing instructions must be at most 24000 bytes",
                    ));
                }
                Some(s.clone())
            }
            Some(_) => return Err(b_err(&format!("{bp}.soul"), "expected string")),
        };
        let color = bobj.get("color").and_then(Value::as_str).unwrap_or("");
        if !MAUS_COLOR_NAMES.contains(&color) {
            return Err(b_err(&format!("{bp}.color"), "unsupported color"));
        }
        let Some(chief) = bobj.get("chiefOfStaff").and_then(Value::as_bool) else {
            return Err(b_err(&format!("{bp}.chiefOfStaff"), "expected boolean"));
        };
        let Some(hidden) = bobj.get("hidden").and_then(Value::as_bool) else {
            return Err(b_err(&format!("{bp}.hidden"), "expected boolean"));
        };
        let Some(pbs_arr) = bobj.get("playbooks").and_then(Value::as_array) else {
            return Err(b_err(&format!("{bp}.playbooks"), "expected array"));
        };
        if pbs_arr.len() > 200 {
            return Err(b_err(&format!("{bp}.playbooks"), "too many playbooks"));
        }
        let mut pbs_out = Vec::with_capacity(pbs_arr.len());
        for (pi, pv) in pbs_arr.iter().enumerate() {
            let pp = format!("{bp}.playbooks.{pi}");
            let Some(pobj) = pv.as_object() else {
                return Err(b_err(&pp, "expected object"));
            };
            let pk = b_key(pobj.get("key"), &format!("{pp}.key"))?;
            let pn = b_name(pobj.get("name"), &format!("{pp}.name"))?;
            let Some(ps) = pobj.get("summary").and_then(Value::as_str) else {
                return Err(b_err(&format!("{pp}.summary"), "expected string"));
            };
            if utf16_len(ps) > 24_000 {
                return Err(b_err(&format!("{pp}.summary"), "too long"));
            }
            let Some(tr_arr) = pobj.get("triggers").and_then(Value::as_array) else {
                return Err(b_err(&format!("{pp}.triggers"), "expected array"));
            };
            if tr_arr.len() > 100 {
                return Err(b_err(&format!("{pp}.triggers"), "too many triggers"));
            }
            let mut trs = Vec::with_capacity(tr_arr.len());
            for (tri, trv) in tr_arr.iter().enumerate() {
                let Some(s) = trv.as_str() else {
                    return Err(b_err(&format!("{pp}.triggers.{tri}"), "expected string"));
                };
                if utf16_len(s) > 2_000 {
                    return Err(b_err(&format!("{pp}.triggers.{tri}"), "too long"));
                }
                trs.push(Value::String(s.to_owned()));
            }
            let Some(pinstr) = pobj.get("instructions").and_then(Value::as_str) else {
                return Err(b_err(&format!("{pp}.instructions"), "expected string"));
            };
            if utf16_len(pinstr) > 200_000 {
                return Err(b_err(&format!("{pp}.instructions"), "too long"));
            }
            pbs_out.push(json!({
                "key": pk, "name": pn, "summary": ps, "triggers": trs, "instructions": pinstr
            }));
        }

        let mut bout = Map::new();
        bout.insert("key".into(), json!(key));
        bout.insert("name".into(), json!(bname));
        if let Some(sec) = section {
            bout.insert("section".into(), json!(sec));
        }
        bout.insert("activeTask".into(), json!(active_task));
        bout.insert("tasks".into(), Value::Array(tasks));
        bout.insert("title".into(), json!(title));
        bout.insert("description".into(), json!(desc));
        if let Some(s) = soul {
            bout.insert("soul".into(), json!(s));
        }
        bout.insert("color".into(), json!(color));
        if let Some(ev) = bobj.get("mascotExpression") {
            let Some(s) = ev.as_str() else {
                return Err(b_err(&format!("{bp}.mascotExpression"), "expected string"));
            };
            if utf16_len(s) > 80 {
                return Err(b_err(&format!("{bp}.mascotExpression"), "too long"));
            }
            bout.insert("mascotExpression".into(), json!(s));
        }
        if let Some(bv) = bobj.get("mascotBody") {
            let Some(s) = bv.as_str() else {
                return Err(b_err(&format!("{bp}.mascotBody"), "expected string"));
            };
            if utf16_len(s) > 40 {
                return Err(b_err(&format!("{bp}.mascotBody"), "too long"));
            }
            bout.insert("mascotBody".into(), json!(s));
        }
        if let Some(fv) = bobj.get("mascotFaceColor") {
            let s = fv.as_str().unwrap_or("");
            if !matches!(s, "white" | "black") {
                return Err(b_err(
                    &format!("{bp}.mascotFaceColor"),
                    "invalid face color",
                ));
            }
            bout.insert("mascotFaceColor".into(), json!(s));
        }
        bout.insert("chiefOfStaff".into(), Value::Bool(chief));
        bout.insert("hidden".into(), Value::Bool(hidden));
        bout.insert("playbooks".into(), Value::Array(pbs_out));
        if let Some(ctv) = bobj.get("connectorTools") {
            let Some(ctobj) = ctv.as_object() else {
                return Err(b_err(&format!("{bp}.connectorTools"), "expected object"));
            };
            for (k, v) in ctobj {
                if !conn_slug.is_match(k) {
                    return Err(b_err(
                        &format!("{bp}.connectorTools.{k}"),
                        "invalid connector",
                    ));
                }
                let Some(tools) = v.get("tools") else {
                    return Err(b_err(&format!("{bp}.connectorTools.{k}.tools"), "required"));
                };
                let ok = tools.as_str() == Some("*")
                    || tools.as_array().is_some_and(|a| {
                        !a.is_empty()
                            && a.len() <= 500
                            && a.iter()
                                .all(|t| t.as_str().is_some_and(|s| conn_tool.is_match(s)))
                    });
                if !ok {
                    return Err(b_err(&format!("{bp}.connectorTools.{k}.tools"), "invalid"));
                }
            }
            bout.insert("connectorTools".into(), ctv.clone());
        }
        if let Some(ts) = bobj.get("toolScope") {
            bout.insert("toolScope".into(), ts.clone());
        }
        if let Some(hm) = bobj.get("helperModel") {
            let Some(b) = hm.as_bool() else {
                return Err(b_err(&format!("{bp}.helperModel"), "expected boolean"));
            };
            bout.insert("helperModel".into(), Value::Bool(b));
        }
        if let Some(mv) = bobj.get("memory") {
            let Some(mobj) = mv.as_object() else {
                return Err(b_err(&format!("{bp}.memory"), "expected object"));
            };
            let Some(file) = mobj.get("file").and_then(Value::as_str) else {
                return Err(b_err(&format!("{bp}.memory.file"), "expected string"));
            };
            if utf16_len(file) > 2_000_000 {
                return Err(b_err(&format!("{bp}.memory.file"), "too long"));
            }
            let Some(topics_arr) = mobj.get("topics").and_then(Value::as_array) else {
                return Err(b_err(&format!("{bp}.memory.topics"), "expected array"));
            };
            if topics_arr.len() > 1_000 {
                return Err(b_err(&format!("{bp}.memory.topics"), "too many topics"));
            }
            let mut topics = Vec::with_capacity(topics_arr.len());
            for (i, t) in topics_arr.iter().enumerate() {
                let Some(tn) = t.get("name").and_then(Value::as_str) else {
                    return Err(b_err(
                        &format!("{bp}.memory.topics.{i}.name"),
                        "expected string",
                    ));
                };
                if !topic_re.is_match(tn) {
                    return Err(b_err(
                        &format!("{bp}.memory.topics.{i}.name"),
                        "invalid topic name",
                    ));
                }
                let Some(tt) = t.get("text").and_then(Value::as_str) else {
                    return Err(b_err(
                        &format!("{bp}.memory.topics.{i}.text"),
                        "expected string",
                    ));
                };
                if utf16_len(tt) > 2_000_000 {
                    return Err(b_err(&format!("{bp}.memory.topics.{i}.text"), "too long"));
                }
                topics.push(json!({ "name": tn, "text": tt }));
            }
            let Some(logs_arr) = mobj.get("logs").and_then(Value::as_array) else {
                return Err(b_err(&format!("{bp}.memory.logs"), "expected array"));
            };
            if logs_arr.len() > 10_000 {
                return Err(b_err(&format!("{bp}.memory.logs"), "too many logs"));
            }
            let mut logs = Vec::with_capacity(logs_arr.len());
            for (i, l) in logs_arr.iter().enumerate() {
                let Some(ln) = l.get("name").and_then(Value::as_str) else {
                    return Err(b_err(
                        &format!("{bp}.memory.logs.{i}.name"),
                        "expected string",
                    ));
                };
                if !log_re.is_match(ln) {
                    return Err(b_err(
                        &format!("{bp}.memory.logs.{i}.name"),
                        "invalid log name",
                    ));
                }
                let Some(lt) = l.get("text").and_then(Value::as_str) else {
                    return Err(b_err(
                        &format!("{bp}.memory.logs.{i}.text"),
                        "expected string",
                    ));
                };
                if utf16_len(lt) > 2_000_000 {
                    return Err(b_err(&format!("{bp}.memory.logs.{i}.text"), "too long"));
                }
                logs.push(json!({ "name": ln, "text": lt }));
            }
            bout.insert(
                "memory".into(),
                json!({ "file": file, "topics": topics, "logs": logs }),
            );
        }
        bots_out.push(Value::Object(bout));
    }

    let Some(groups_arr) = root.get("groups").and_then(Value::as_array) else {
        return Err(b_err("groups", "expected array"));
    };
    if groups_arr.len() > 2_000 {
        return Err(b_err("groups", "too many groups"));
    }
    let mut groups_out = Vec::with_capacity(groups_arr.len());
    for (gi, gv) in groups_arr.iter().enumerate() {
        let gp = format!("groups.{gi}");
        let Some(gobj) = gv.as_object() else {
            return Err(b_err(&gp, "expected object"));
        };
        let key = b_key(gobj.get("key"), &format!("{gp}.key"))?;
        let gname = b_name(gobj.get("name"), &format!("{gp}.name"))?;
        let section = match gobj.get("section") {
            None => None,
            Some(Value::String(s)) if utf16_len(s) <= 200 => Some(s.clone()),
            _ => return Err(b_err(&format!("{gp}.section"), "invalid section")),
        };
        let active_task = b_key(gobj.get("activeTask"), &format!("{gp}.activeTask"))?;
        let Some(tasks_arr) = gobj.get("tasks").and_then(Value::as_array) else {
            return Err(b_err(&format!("{gp}.tasks"), "expected array"));
        };
        let tasks = parse_backup_tasks(tasks_arr, &gp)?;
        let Some(mem_arr) = gobj.get("memberIds").and_then(Value::as_array) else {
            return Err(b_err(&format!("{gp}.memberIds"), "expected array"));
        };
        if mem_arr.len() > 200 {
            return Err(b_err(&format!("{gp}.memberIds"), "too many members"));
        }
        let mut member_ids = Vec::with_capacity(mem_arr.len());
        for (mi, mv) in mem_arr.iter().enumerate() {
            member_ids.push(b_key(Some(mv), &format!("{gp}.memberIds.{mi}"))?);
        }
        let Some(dm) = gobj.get("dm").and_then(Value::as_bool) else {
            return Err(b_err(&format!("{gp}.dm"), "expected boolean"));
        };
        let Some(bulletin) = gobj.get("bulletin").and_then(Value::as_str) else {
            return Err(b_err(&format!("{gp}.bulletin"), "expected string"));
        };
        if utf16_len(bulletin) > 200_000 {
            return Err(b_err(&format!("{gp}.bulletin"), "too long"));
        }
        let Some(resp_obj) = gobj.get("defaultResponder").and_then(Value::as_object) else {
            return Err(b_err(&format!("{gp}.defaultResponder"), "expected object"));
        };
        let rkind = resp_obj.get("kind").and_then(Value::as_str).unwrap_or("");
        let responder = match rkind {
            "member" => json!({
                "kind": "member",
                "botId": b_key(resp_obj.get("botId"), &format!("{gp}.defaultResponder.botId"))?
            }),
            "everyone" => json!({ "kind": "everyone" }),
            "mentions" => json!({ "kind": "mentions" }),
            "auto" => {
                let mut r = Map::new();
                r.insert("kind".into(), json!("auto"));
                if let Some(fb) = resp_obj.get("fallbackBotId") {
                    r.insert(
                        "fallbackBotId".into(),
                        Value::String(b_key(
                            Some(fb),
                            &format!("{gp}.defaultResponder.fallbackBotId"),
                        )?),
                    );
                }
                Value::Object(r)
            }
            _ if resp_obj.get("kind").is_some_and(Value::is_string) => {
                if let Some(first) = member_ids.first() {
                    json!({ "kind": "member", "botId": first })
                } else {
                    json!({ "kind": "mentions" })
                }
            }
            _ => {
                return Err(b_err(
                    &format!("{gp}.defaultResponder"),
                    "invalid responder",
                ));
            }
        };
        let mut gout = Map::new();
        gout.insert("key".into(), json!(key));
        gout.insert("name".into(), json!(gname));
        if let Some(sec) = section {
            gout.insert("section".into(), json!(sec));
        }
        gout.insert("activeTask".into(), json!(active_task));
        gout.insert("tasks".into(), Value::Array(tasks));
        gout.insert("memberIds".into(), json!(member_ids));
        gout.insert("dm".into(), Value::Bool(dm));
        gout.insert("bulletin".into(), json!(bulletin));
        gout.insert("defaultResponder".into(), responder);
        groups_out.push(Value::Object(gout));
    }

    let Some(routines_arr) = root.get("routines").and_then(Value::as_array) else {
        return Err(b_err("routines", "expected array"));
    };
    if routines_arr.len() > 2_000 {
        return Err(b_err("routines", "too many routines"));
    }
    let mut routines_out = Vec::with_capacity(routines_arr.len());
    for (ri, rv) in routines_arr.iter().enumerate() {
        let rp = format!("routines.{ri}");
        let Some(robj) = rv.as_object() else {
            return Err(b_err(&rp, "expected object"));
        };
        let rname = b_name(robj.get("name"), &format!("{rp}.name"))?;
        let Some(prompt) = robj.get("prompt").and_then(Value::as_str).map(trim) else {
            return Err(b_err(&format!("{rp}.prompt"), "expected string"));
        };
        if prompt.is_empty() || utf16_len(prompt) > 200_000 {
            return Err(b_err(&format!("{rp}.prompt"), "invalid prompt"));
        }
        let target = robj.get("target").and_then(Value::as_str).unwrap_or("");
        if !matches!(target, "bot" | "room-goal") {
            return Err(b_err(&format!("{rp}.target"), "invalid target"));
        }
        let rbot = b_key(robj.get("botId"), &format!("{rp}.botId"))?;
        let rgroup = match robj.get("groupId") {
            None => None,
            Some(v) => Some(b_key(Some(v), &format!("{rp}.groupId"))?),
        };
        let run_on = robj.get("runOn").and_then(Value::as_str).unwrap_or("");
        if !matches!(run_on, "maus" | "cloud") {
            return Err(b_err(&format!("{rp}.runOn"), "invalid runOn"));
        }
        let Some(sched) = robj.get("schedule").and_then(Value::as_object) else {
            return Err(b_err(&format!("{rp}.schedule"), "expected object"));
        };
        let skind = sched.get("type").and_then(Value::as_str).unwrap_or("");
        let sched_out = match skind {
            "once" => {
                json!({ "type": "once", "at": b_ts(sched.get("at"), &format!("{rp}.schedule.at"))? })
            }
            "daily" => {
                let t = sched.get("time").and_then(Value::as_str).unwrap_or("");
                if !clock_re.is_match(t) {
                    return Err(b_err(&format!("{rp}.schedule.time"), "must use HH:MM"));
                }
                let Some(wd) = sched.get("weekdays").and_then(Value::as_array) else {
                    return Err(b_err(&format!("{rp}.schedule.weekdays"), "expected array"));
                };
                if wd.is_empty()
                    || wd.len() > 7
                    || !wd
                        .iter()
                        .all(|d| d.as_i64().is_some_and(|n| (0..=6).contains(&n)))
                {
                    return Err(b_err(
                        &format!("{rp}.schedule.weekdays"),
                        "invalid weekdays",
                    ));
                }
                json!({ "type": "daily", "time": t, "weekdays": wd })
            }
            "interval" => {
                let Some(em) = sched.get("everyMinutes").and_then(Value::as_i64) else {
                    return Err(b_err(
                        &format!("{rp}.schedule.everyMinutes"),
                        "expected int",
                    ));
                };
                let Some(anc) = sched.get("anchorAt").and_then(Value::as_i64) else {
                    return Err(b_err(&format!("{rp}.schedule.anchorAt"), "expected int"));
                };
                if !(5..=1440).contains(&em) || !(0..=8_640_000_000_000_000).contains(&anc) {
                    return Err(b_err(&format!("{rp}.schedule"), "invalid interval"));
                }
                json!({ "type": "interval", "everyMinutes": em, "anchorAt": anc })
            }
            _ => {
                return Err(b_err(
                    &format!("{rp}.schedule.type"),
                    "invalid schedule type",
                ));
            }
        };
        let Some(dur) = robj.get("durationMinutes").and_then(Value::as_f64) else {
            return Err(b_err(&format!("{rp}.durationMinutes"), "expected number"));
        };
        if !dur.is_finite() || dur <= 0.0 {
            return Err(b_err(&format!("{rp}.durationMinutes"), "must be positive"));
        }
        let mut rout = Map::new();
        rout.insert("name".into(), json!(rname));
        rout.insert("prompt".into(), json!(prompt));
        rout.insert("target".into(), json!(target));
        rout.insert("botId".into(), json!(rbot));
        if let Some(g) = rgroup {
            rout.insert("groupId".into(), json!(g));
        }
        rout.insert("runOn".into(), json!(run_on));
        rout.insert("schedule".into(), sched_out);
        rout.insert(
            "durationMinutes".into(),
            robj.get("durationMinutes").cloned().unwrap_or(json!(dur)),
        );
        if let Some(tm) = robj.get("timeoutMinutes") {
            let Some(n) = tm.as_i64() else {
                return Err(b_err(&format!("{rp}.timeoutMinutes"), "expected integer"));
            };
            if !(5..=1440).contains(&n) {
                return Err(b_err(&format!("{rp}.timeoutMinutes"), "out of range"));
            }
            rout.insert("timeoutMinutes".into(), json!(n));
        }
        if let Some(ch) = robj.get("checks") {
            let Some(arr) = ch.as_array() else {
                return Err(b_err(&format!("{rp}.checks"), "expected array"));
            };
            if arr.len() > 3
                || !arr
                    .iter()
                    .all(|v| matches!(v.as_str(), Some("calendar" | "mail" | "runs")))
            {
                return Err(b_err(&format!("{rp}.checks"), "invalid checks"));
            }
            rout.insert("checks".into(), ch.clone());
        }
        if let Some(ac) = robj.get("access") {
            if ac.as_str() != Some("read-and-draft") {
                return Err(b_err(&format!("{rp}.access"), "invalid access"));
            }
            rout.insert("access".into(), ac.clone());
        }
        if let Some(dl) = robj.get("deliver") {
            if dl.as_str() != Some("brief") {
                return Err(b_err(&format!("{rp}.deliver"), "invalid deliver"));
            }
            rout.insert("deliver".into(), dl.clone());
        }
        routines_out.push(Value::Object(rout));
    }

    // Reference graph checks (`shared/team-backup.ts:171-220`)
    let mut bot_set = HashSet::new();
    for b in &bots_out {
        let k = b.get("key").and_then(Value::as_str).unwrap_or("");
        if !bot_set.insert(k) {
            return Err("Invalid backup: duplicate bot key".to_owned());
        }
    }
    let mut group_set = HashSet::new();
    for g in &groups_out {
        let k = g.get("key").and_then(Value::as_str).unwrap_or("");
        if !group_set.insert(k) {
            return Err("Invalid backup: duplicate room key".to_owned());
        }
    }
    let mut chiefs = HashSet::new();
    for b in &bots_out {
        if b.get("chiefOfStaff").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let sec = trim(b.get("section").and_then(Value::as_str).unwrap_or(""));
        let hidden = b.get("hidden").and_then(Value::as_bool) == Some(true);
        if chiefs.contains(sec) || hidden {
            return Err(
                "Invalid backup: a section must have at most one visible Chief of Staff".to_owned(),
            );
        }
        chiefs.insert(sec);
    }
    for g in &groups_out {
        let mems: Vec<&str> = g
            .get("memberIds")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if mems.iter().any(|m| !bot_set.contains(m)) {
            return Err("Invalid backup: unknown room member".to_owned());
        }
        let mut mset = HashSet::new();
        for m in &mems {
            if !mset.insert(*m) {
                return Err("Invalid backup: duplicate room member".to_owned());
            }
        }
        let resp = g.get("defaultResponder").and_then(Value::as_object);
        let lead = match resp.and_then(|r| r.get("kind")).and_then(Value::as_str) {
            Some("member") => resp.and_then(|r| r.get("botId")).and_then(Value::as_str),
            Some("auto") => resp
                .and_then(|r| r.get("fallbackBotId"))
                .and_then(Value::as_str),
            _ => None,
        };
        if let Some(l) = lead
            && !mems.contains(&l)
        {
            return Err("Invalid backup: room responder is not a member".to_owned());
        }
        let dm = g.get("dm").and_then(Value::as_bool) == Some(true);
        let tlen = g.get("tasks").and_then(Value::as_array).map_or(0, Vec::len);
        if dm && (mems.len() != 2 || tlen != 1) {
            return Err("Invalid backup: invalid direct-message room".to_owned());
        }
    }
    for r in &routines_out {
        let rbot = r.get("botId").and_then(Value::as_str).unwrap_or("");
        if !bot_set.contains(rbot) {
            return Err("Invalid backup: unknown routine bot".to_owned());
        }
        if r.get("target").and_then(Value::as_str) == Some("room-goal") {
            if r.get("runOn").and_then(Value::as_str) != Some("maus") {
                return Err("Invalid backup: room goals must run on this computer".to_owned());
            }
            if let Some(gid) = r.get("groupId").and_then(Value::as_str) {
                let found = groups_out
                    .iter()
                    .find(|g| g.get("key").and_then(Value::as_str) == Some(gid));
                let ok = found.is_some_and(|g| {
                    g.get("dm").and_then(Value::as_bool) != Some(true)
                        && g.get("memberIds")
                            .and_then(Value::as_array)
                            .is_some_and(|a| a.iter().any(|m| m.as_str() == Some(rbot)))
                });
                if !group_set.contains(gid) || !ok {
                    return Err("Invalid backup: unknown routine room or coordinator".to_owned());
                }
            }
        }
    }

    for entry in bots_out.iter().chain(groups_out.iter()) {
        let tasks = entry
            .get("tasks")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut task_set = HashSet::new();
        for t in tasks {
            let tk = t.get("key").and_then(Value::as_str).unwrap_or("");
            if !task_set.insert(tk) {
                return Err("Invalid backup: duplicate task key".to_owned());
            }
        }
        let active = entry
            .get("activeTask")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !task_set.contains(active) {
            return Err("Invalid backup: unknown active task".to_owned());
        }
        for t in tasks {
            let msgs = t
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut msg_set = HashSet::new();
            for m in msgs {
                let mid = m.get("id").and_then(Value::as_str).unwrap_or("");
                if !msg_set.insert(mid) {
                    return Err("Invalid backup: duplicate message key".to_owned());
                }
            }
            let mut seen = HashSet::new();
            for m in msgs {
                let mid = m.get("id").and_then(Value::as_str).unwrap_or("");
                if let Some(pid) = m.get("parentId").and_then(Value::as_str)
                    && !seen.contains(pid)
                {
                    return Err("Invalid backup: invalid conversation branch".to_owned());
                }
                if let Some(rid) = m.get("replyToId").and_then(Value::as_str)
                    && !msg_set.contains(rid)
                {
                    return Err("Invalid backup: unknown reply".to_owned());
                }
                seen.insert(mid);
            }
            if let Some(leaf) = t.get("activeLeafId").and_then(Value::as_str)
                && !msg_set.contains(leaf)
            {
                return Err("Invalid backup: unknown conversation head".to_owned());
            }
        }
    }

    Ok(json!({
        "format": "openmaus.backup",
        "version": 1,
        "name": name,
        "exportedAt": exported_at,
        "warnings": warnings,
        "bots": bots_out,
        "groups": groups_out,
        "routines": routines_out,
    }))
}

pub(super) enum ImportBackupOutcome {
    Ok(Value),
    Bad(String),
    NotPorted(String),
}

/// `importTeamBackup` (`server/team-backup.ts:144-271`).
pub(super) fn import_team_backup(
    app: &App,
    store: &mut Store,
    input: &Value,
    visibility: Option<&Value>,
) -> ImportBackupOutcome {
    let backup = match parse_team_backup(input) {
        Ok(b) => b,
        Err(e) => return ImportBackupOutcome::Bad(e),
    };
    if backup
        .get("groups")
        .and_then(Value::as_array)
        .is_some_and(|g| !g.is_empty())
    {
        return ImportBackupOutcome::NotPorted(
            "importing a team backup with rooms (groups)".to_owned(),
        );
    }
    if backup
        .get("routines")
        .and_then(Value::as_array)
        .is_some_and(|r| !r.is_empty())
    {
        return ImportBackupOutcome::NotPorted("importing a team backup with routines".to_owned());
    }

    let data_dir = app.data_dir();
    let existing_bot_ids: HashSet<String> = store
        .bots
        .iter()
        .filter_map(|b| get_str(b, "id").map(str::to_owned))
        .collect();
    let mut taken_names: HashSet<String> = store
        .bots
        .iter()
        .filter_map(|b| get_str(b, "name").map(|s| trim(s).to_lowercase()))
        .collect();
    let mut taken_sections: HashSet<String> = store
        .sections()
        .into_iter()
        .map(|s| s.to_lowercase())
        .collect();
    for b in &store.bots {
        taken_sections.insert(trim(get_str(b, "section").unwrap_or("")).to_lowercase());
    }
    let mut sections_map: HashMap<String, String> = HashMap::new();
    let mut section_for = |sec: Option<&str>| -> String {
        let key = trim(sec.unwrap_or("")).to_owned();
        if let Some(existing) = sections_map.get(&key) {
            return existing.clone();
        }
        let label = if key.is_empty() {
            "Imported bots"
        } else {
            &key
        };
        let chosen = take_import_name(label, &mut taken_sections, 60);
        sections_map.insert(key, chosen.clone());
        chosen
    };

    let source_bots = backup
        .get("bots")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut bot_ids: HashMap<String, String> = HashMap::new();
    let mut created_ids: Vec<String> = Vec::new();

    let run = (|| -> Result<(), String> {
        for source in source_bots {
            let sobj = source.as_object().ok_or("invalid backup bot")?;
            let skey = get_str(sobj, "key").unwrap_or("").to_owned();
            let bname =
                take_import_name(get_str(sobj, "name").unwrap_or(""), &mut taken_names, 100);
            let sec = section_for(get_str(sobj, "section"));
            let mut profile = Obj::new();
            profile.insert("name".into(), json!(bname));
            profile.insert("title".into(), json!(get_str(sobj, "title").unwrap_or("")));
            profile.insert(
                "description".into(),
                json!(get_str(sobj, "description").unwrap_or("")),
            );
            if let Some(soul) = get_str(sobj, "soul") {
                profile.insert("soul".into(), json!(soul));
            }
            profile.insert(
                "color".into(),
                json!(get_str(sobj, "color").unwrap_or("cyan")),
            );
            if let Some(expr) = get_str(sobj, "mascotExpression") {
                profile.insert("mascotExpression".into(), json!(expr));
            }
            profile.insert(
                "mascotBody".into(),
                json!(bot_body_id(get_str(sobj, "mascotBody"))),
            );
            if let Some(face) = get_str(sobj, "mascotFaceColor") {
                profile.insert("mascotFaceColor".into(), json!(face));
            }
            profile.insert("section".into(), json!(sec));
            if let Some(vis) = visibility {
                profile.insert("visibility".into(), vis.clone());
            }
            let created = store.create_bot(&profile, false, None)?;
            let new_bot_id = get_str(&created, "id").unwrap_or("").to_owned();
            created_ids.push(new_bot_id.clone());
            bot_ids.insert(skey, new_bot_id.clone());

            let mut patch = Obj::new();
            patch.insert("composio".into(), Value::Bool(false));
            patch.insert("computer".into(), json!("off"));
            patch.insert("browser".into(), Value::Bool(false));
            patch.insert("autoApprove".into(), Value::Bool(false));
            patch.insert("connectorTools".into(), json!({}));
            if let Some(ts) = sobj.get("toolScope") {
                patch.insert("toolScope".into(), ts.clone());
            }
            patch.insert(
                "hidden".into(),
                Value::Bool(sobj.get("hidden").and_then(Value::as_bool).unwrap_or(false)),
            );
            patch.insert(
                "chiefOfStaff".into(),
                Value::Bool(
                    sobj.get("chiefOfStaff")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ),
            );
            patch.insert(
                "playbooks".into(),
                sobj.get("playbooks").cloned().unwrap_or_else(|| json!([])),
            );
            if sobj.get("helperModel").and_then(Value::as_bool) == Some(false) {
                patch.insert("helperModel".into(), Value::Bool(false));
            }
            store.patch_bot(&new_bot_id, &patch)?;

            if let Some(mem) = sobj.get("memory").and_then(Value::as_object) {
                restore_memory(data_dir, &new_bot_id, mem)?;
            }
        }

        for source in source_bots {
            let sobj = source.as_object().ok_or("invalid backup bot")?;
            let skey = get_str(sobj, "key").unwrap_or("");
            let bot_id = bot_ids[skey].clone();
            let base_thread_id = store
                .bot(&bot_id)
                .and_then(|b| get_str(b, "threadId"))
                .unwrap_or("")
                .to_owned();
            let src_tasks = sobj
                .get("tasks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let active_key = get_str(sobj, "activeTask").unwrap_or("");
            let mut task_records: Vec<Value> = Vec::with_capacity(src_tasks.len());
            let mut thread_ids: Vec<String> = Vec::with_capacity(src_tasks.len());
            let mut active_thread = base_thread_id.clone();

            for (i, tval) in src_tasks.iter().enumerate() {
                let tobj = tval.as_object().ok_or("invalid backup task")?;
                let tid = if i == 0 {
                    base_thread_id.clone()
                } else {
                    uuid::Uuid::new_v4().to_string()
                };
                if get_str(tobj, "key") == Some(active_key) {
                    active_thread = tid.clone();
                }
                thread_ids.push(tid.clone());
                let created_at = tobj.get("createdAt").and_then(Value::as_f64).unwrap_or(0.0);
                let msgs = tobj
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut newest = created_at;
                for m in msgs {
                    if let Some(at) = m.get("at").and_then(Value::as_f64)
                        && at > newest
                    {
                        newest = at;
                    }
                }
                let mut tr = Map::new();
                tr.insert("threadId".into(), json!(tid));
                tr.insert("title".into(), json!(get_str(tobj, "title").unwrap_or("")));
                tr.insert(
                    "createdAt".into(),
                    tobj.get("createdAt").cloned().unwrap_or(json!(0)),
                );
                tr.insert("resumeCursors".into(), json!({}));
                tr.insert("activity".into(), json!("idle"));
                tr.insert("busy".into(), Value::Bool(false));
                tr.insert("unread".into(), Value::Bool(false));
                if truthy(tobj.get("titleFromFirstMessage")) {
                    tr.insert("titleFromFirstMessage".into(), Value::Bool(true));
                }
                if truthy(tobj.get("outside")) {
                    tr.insert("outside".into(), Value::Bool(true));
                }
                if let Some(ob) = tobj.get("openedBy").and_then(Value::as_object)
                    && let Some(old_bid) = get_str(ob, "botId")
                    && let Some(new_bid) = bot_ids.get(old_bid)
                {
                    let mut o = Map::new();
                    o.insert("botId".into(), json!(new_bid));
                    o.insert("name".into(), json!(get_str(ob, "name").unwrap_or("")));
                    o.insert("at".into(), ob.get("at").cloned().unwrap_or(json!(0)));
                    if let Some(k) = get_str(ob, "kind") {
                        o.insert("kind".into(), json!(k));
                    }
                    tr.insert("openedBy".into(), Value::Object(o));
                }
                if let Some(cb) = tobj.get("closedBy").and_then(Value::as_object)
                    && let Some(old_bid) = get_str(cb, "botId")
                    && let Some(new_bid) = bot_ids.get(old_bid)
                {
                    tr.insert(
                        "closedBy".into(),
                        json!({
                            "botId": new_bid,
                            "name": get_str(cb, "name").unwrap_or(""),
                            "at": cb.get("at").cloned().unwrap_or(json!(0)),
                        }),
                    );
                }
                if tobj.get("pinned").and_then(Value::as_bool) == Some(true) {
                    tr.insert("pinned".into(), Value::Bool(true));
                }
                tr.insert("updatedAt".into(), json!(newest as i64));
                task_records.push(Value::Object(tr));
            }

            let mut patch = Obj::new();
            patch.insert("tasks".into(), Value::Array(task_records));
            patch.insert("threadId".into(), json!(active_thread));
            store.patch_bot(&bot_id, &patch)?;

            for (i, tval) in src_tasks.iter().enumerate() {
                let tobj = tval.as_object().ok_or("invalid backup task")?;
                let src_msgs = tobj
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut id_map: HashMap<String, String> = HashMap::with_capacity(src_msgs.len());
                for m in src_msgs {
                    if let Some(old_id) = m.get("id").and_then(Value::as_str) {
                        id_map.insert(old_id.to_owned(), uuid::Uuid::new_v4().to_string());
                    }
                }
                let mut restored_msgs: Vec<Obj> = Vec::with_capacity(src_msgs.len());
                for m in src_msgs {
                    let mobj = m.as_object().ok_or("invalid message")?;
                    let old_id = get_str(mobj, "id").unwrap_or("");
                    let new_id = id_map[old_id].clone();
                    let role = get_str(mobj, "role").unwrap_or("user");
                    let raw_text = get_str(mobj, "text").unwrap_or("");
                    let from_obj = mobj.get("from").and_then(Value::as_object);
                    let from_known = from_obj
                        .and_then(|f| get_str(f, "botId"))
                        .and_then(|id| bot_ids.get(id));

                    let mut mo = Obj::new();
                    mo.insert("id".into(), json!(new_id));
                    mo.insert("kind".into(), json!("text"));
                    mo.insert("role".into(), json!(role));
                    mo.insert("text".into(), json!(raw_text));
                    mo.insert("at".into(), mobj.get("at").cloned().unwrap_or(json!(0)));
                    if (from_obj.is_none() || from_known.is_some())
                        && let Some((t, c, p)) = restored_goal_words(mobj)
                    {
                        mo.insert("text".into(), json!(t));
                        mo.insert("textCode".into(), json!(c));
                        mo.insert("textParams".into(), p);
                    }
                    let parent = mobj
                        .get("parentId")
                        .and_then(Value::as_str)
                        .and_then(|pid| id_map.get(pid))
                        .cloned();
                    mo.insert(
                        "parentId".into(),
                        parent.map(Value::String).unwrap_or(Value::Null),
                    );
                    if let Some(rid) = mobj
                        .get("replyToId")
                        .and_then(Value::as_str)
                        .and_then(|id| id_map.get(id))
                    {
                        mo.insert("replyToId".into(), json!(rid));
                    }
                    if let Some(fobj) = from_obj {
                        if let Some(new_from_id) = from_known {
                            let mut f = fobj.clone();
                            f.insert("botId".into(), json!(new_from_id));
                            mo.insert("from".into(), Value::Object(f));
                        } else {
                            let fname = get_str(fobj, "name").unwrap_or("");
                            mo.insert("text".into(), json!(format!("{fname}:\n{raw_text}")));
                        }
                    }
                    if let Some(pp) = mobj.get("peerPost").filter(|v| v.is_object()) {
                        mo.insert("peerPost".into(), pp.clone());
                    }
                    if mobj.get("serverCard").and_then(Value::as_bool) == Some(true)
                        && role == "bot"
                    {
                        mo.insert("serverCard".into(), Value::Bool(true));
                    }
                    restored_msgs.push(mo);
                }
                let active_leaf = tobj
                    .get("activeLeafId")
                    .and_then(Value::as_str)
                    .and_then(|id| id_map.get(id))
                    .cloned();
                store.import_transcript(&thread_ids[i], &restored_msgs, active_leaf.as_deref())?;
            }
        }
        Ok(())
    })();

    if let Err(err) = run {
        // Rollback every fresh bot and empty section
        let to_remove: Vec<String> = store
            .bots
            .iter()
            .filter_map(|b| get_str(b, "id").map(str::to_owned))
            .filter(|id| !existing_bot_ids.contains(id))
            .collect();
        for id in to_remove {
            let _ = store.delete_bot(&id);
        }
        for sec in sections_map.values() {
            if store.sections().iter().any(|s| s == sec) {
                let _ = store.change_empty_section(sec, None);
            }
        }
        return ImportBackupOutcome::Bad(err);
    }

    let mut public_bots = Vec::with_capacity(created_ids.len());
    for id in &created_ids {
        if let Ok(pb) = store.public_bot(id) {
            store.broadcast(json!({ "kind": "bot", "bot": pb }));
            public_bots.push(pb);
        }
    }
    ImportBackupOutcome::Ok(json!({
        "name": backup.get("name").and_then(Value::as_str).unwrap_or(""),
        "bots": public_bots,
        "groups": [],
        "routines": [],
    }))
}
