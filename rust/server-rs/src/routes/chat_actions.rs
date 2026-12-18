//! Additional bot chat action routes (`server/routes/bot-messages.ts`,
//! `server/routes/helper-suggestion.ts`, `server/index.ts:14730`, F07):
//! - `GET /api/bots/{id}/requests/{requestId}`
//! - `POST /api/bots/{id}/requests/{requestId}/interrupt`
//! - `POST /api/bots/{id}/active-branch`
//! - `POST /api/bots/{id}/start-fresh`
//! - `POST /api/bots/{id}/context`
//! - `POST /api/bots/{id}/compact`
//! - `POST /api/bots/{id}/helper-followup`
//! - `POST /api/bots/{id}/messages/{messageId}/edit`
//! - `DELETE /api/bots/{id}/queue/{queueId}`
//! - `POST /api/bots/{id}/queue/{queueId}/steer`
//! - `POST /api/helpers/suggestion/not-now`
//!
//! Not ported (`501`, before mutating state):
//! - `POST /api/bots/{id}/compact` when the bot/thread is idle (`compactOnly` turn execution)
//! - `POST /api/bots/{id}/context` when a warm, non-outdated CLI session is live for the thread
//! - `POST /api/bots/{id}/messages/{messageId}/edit` when all checks pass and a new branched turn
//!   would start (`editedMessageId` turn dispatch)

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use openmausbot_runtime::send::{AcceptedSend, accepted_send_match, parse_send_id};
use serde_json::{Value, json};

use crate::ask_question::is_persistent_question_card;
use crate::js::{
    Obj, clean, get_i64, get_str, now_ms, obj, stringify_raw, trim, truthy, undefined, utf16_len,
};
use crate::store::{Store, write_atomic_mode};
use crate::turn::App;
use crate::wire::slim_message;

use super::bot_messages::PINNED_CLIENT_THREAD_ERROR;
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::team_context::js_try_to_string;
use super::webhooks::no_route;
use super::{
    Answer, Incoming, NO_SUCH_BOT, failed, is_id, json_answer, param, read_body, read_body_limited,
    refuse,
};

const REQUEST_SCHEMA_ERROR: &str = "A pinned thread and exact request snapshot are required";
const HELPER_SUGGESTION_BODY_LIMIT: usize = 2048;
const SUGGESTION_FILE: &str = "helper-suggestion.json";
const MAX_OFFERS: usize = 2;
const FOLLOWUP_APP_NAMES: usize = 3;

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "POST /api/bots/{id}/messages/guarded",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("messages"),
            Seg::Lit("guarded"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(guarded_send_not_ported),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/requests/{requestId}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("requests"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(get_guarded_request),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/requests/{requestId}/interrupt",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("requests"),
            Seg::Id,
            Seg::Lit("interrupt"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(interrupt_guarded_request),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/active-branch",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("active-branch")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(active_branch),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/start-fresh",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("start-fresh")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(start_fresh_route),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/context",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("context")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(context_breakdown),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/compact",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("compact")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(compact_thread),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/helper-followup",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("helper-followup")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(helper_followup_route),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/messages/{messageId}/edit",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("messages"),
            Seg::Id,
            Seg::Lit("edit"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(edit_message),
    },
    RouteSpec {
        label: "DELETE /api/bots/{id}/queue/{queueId}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("queue"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(delete_queued_message),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/queue/{queueId}/steer",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("queue"),
            Seg::Id,
            Seg::Lit("steer"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Async(|app, req, p| {
            Box::pin(steer_queued_message(app, req, p[0], p[1]))
        }),
    },
    RouteSpec {
        label: "POST /api/helpers/suggestion/not-now",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("helpers"),
            Seg::Lit("suggestion"),
            Seg::Lit("not-now"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(helper_suggestion_not_now),
    },
];

fn is_request_send_id(id: &str) -> bool {
    (16..=80).contains(&id.len()) && is_id(id)
}

fn private_no_store(answer: Answer) -> Answer {
    match answer {
        Answer::Json(status, body) => Answer::Bytes {
            status,
            headers: vec![
                ("cache-control".to_owned(), "private, no-store".to_owned()),
                ("content-type".to_owned(), "application/json".to_owned()),
            ],
            body: body.into_bytes(),
        },
        other => other,
    }
}

fn request_conflict(message: &str) -> Answer {
    json_answer(
        409,
        json!({ "error": message, "code": "guarded_request_changed" }),
    )
}

fn require_pinned_client_thread(
    store: &Store,
    request: &Incoming<'_>,
    bot_id: &str,
    raw_thread_id: Option<&Value>,
) -> Result<(), Answer> {
    if raw_thread_id.is_none()
        && (request.is_paired_session || request.companion)
        && store.tasks_len(bot_id) > 1
    {
        return Err(refuse(409, PINNED_CLIENT_THREAD_ERROR));
    }
    Ok(())
}

/// `requestedTaskBot(botId, rawThreadId)` (`server/index.ts:2217-2227`).
fn requested_task_bot(
    store: &Store,
    bot_id: &str,
    raw_thread_id: Option<&Value>,
) -> Result<(Obj, String), Answer> {
    let Some(profile) = store.bot(bot_id) else {
        return Err(refuse(404, NO_SUCH_BOT));
    };
    let thread_id = match raw_thread_id {
        None => get_str(profile, "threadId").unwrap_or("").to_owned(),
        Some(Value::String(id)) if is_id(id) => id.clone(),
        Some(_) => return Err(refuse(400, "threadId must be a task id")),
    };
    let Some(projected) = store.project_bot_for_task(bot_id, &thread_id) else {
        return Err(refuse(404, "no such task"));
    };
    Ok((projected, thread_id))
}

/// `requestNeedsInput(message)` (`server/guarded-requests.ts:55-60`).
fn request_needs_input(message: &Obj) -> bool {
    if let Some(card) = message.get("card").and_then(Value::as_object)
        && truthy(card.get("requestId"))
        && !truthy(card.get("answered"))
        && !truthy(card.get("dismissed"))
        && !truthy(card.get("expired"))
        && !is_persistent_question_card(Some(card))
    {
        return true;
    }
    if let Some(conn) = message.get("connector").and_then(Value::as_object)
        && !truthy(conn.get("dismissed"))
        && !truthy(conn.get("resumed"))
        && get_str(conn, "status") != Some("connected")
    {
        return true;
    }
    if let Some(secret) = message.get("secret").and_then(Value::as_object)
        && !truthy(secret.get("provided"))
        && !truthy(secret.get("dismissed"))
        && !truthy(secret.get("superseded"))
    {
        return true;
    }
    if let Some(sign_in) = message.get("signIn").and_then(Value::as_object)
        && matches!(
            get_str(sign_in, "status"),
            Some("waiting" | "signing-in" | "needs-code")
        )
        && !truthy(sign_in.get("dismissed"))
    {
        return true;
    }
    false
}

struct GuardedSnapshot {
    message_id: String,
    active_leaf_id: Option<String>,
    phase: &'static str,
    active_turn_id: Option<String>,
    execution_id: Option<String>,
    json: Value,
}

/// `guardedRequestSnapshot(botId, threadId, sendId)` (`server/index.ts:4512-4540`,
/// `server/guarded-requests.ts:18-43`).
fn guarded_request_snapshot(
    store: &mut Store,
    bot_id: &str,
    thread_id: &str,
    send_id: &str,
) -> Result<GuardedSnapshot, Answer> {
    if store.task_by_thread(bot_id, thread_id).is_none() {
        return Err(request_conflict("No such conversation for this bot"));
    }
    let active_leaf_id = store.active_leaf(thread_id).map_err(failed)?;
    let busy = store.thread_busy(bot_id, thread_id);
    let all_messages = store.messages_for(thread_id).map_err(failed)?.clone();

    let sources: Vec<&Obj> = all_messages
        .iter()
        .filter(|m| get_str(m, "sendId") == Some(send_id))
        .collect();
    let Some(source) = sources.first().copied() else {
        return Err(request_conflict(
            "No unique acknowledged user request matches this sendId",
        ));
    };
    if sources.len() != 1
        || get_str(source, "role") != Some("user")
        || get_str(source, "kind") != Some("text")
        || truthy(source.get("steered"))
        || truthy(source.get("peerAsk"))
    {
        return Err(request_conflict(
            "No unique acknowledged user request matches this sendId",
        ));
    }
    let source_id = get_str(source, "id").unwrap_or("");
    let by_id: HashMap<&str, &Obj> = all_messages
        .iter()
        .filter_map(|m| Some((get_str(m, "id")?, m)))
        .collect();

    let mut path_rev: Vec<&Obj> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut cur = active_leaf_id.as_deref();
    while let Some(id) = cur {
        if !seen.insert(id) {
            return Err(request_conflict(
                "The request no longer owns this conversation",
            ));
        }
        let Some(msg) = by_id.get(id).copied() else {
            return Err(request_conflict(
                "The request no longer owns this conversation",
            ));
        };
        path_rev.push(msg);
        if id == source_id {
            break;
        }
        if path_rev.len() >= 500 {
            return Err(refuse(
                413,
                "Open this request in the workspace; its transcript exceeds the response limit",
            ));
        }
        cur = get_str(msg, "parentId");
    }
    path_rev.reverse();
    let path = path_rev;
    if path.first().and_then(|m| get_str(m, "id")) != Some(source_id)
        || path[1..].iter().any(|m| get_str(m, "role") == Some("user"))
    {
        return Err(request_conflict(
            "The request no longer owns this conversation",
        ));
    }
    let ancestors: HashSet<&str> = path.iter().filter_map(|m| get_str(m, "id")).collect();
    if all_messages.iter().any(|m| {
        get_str(m, "parentId").is_some_and(|p| ancestors.contains(p))
            && get_str(m, "id").is_some_and(|id| !seen.contains(id))
    }) {
        return Err(request_conflict(
            "The request no longer owns this conversation",
        ));
    }

    let message_id = source_id.to_owned();
    let waiting = path.iter().any(|m| request_needs_input(m));
    let latest_terminal = path.iter().rev().find(|m| {
        get_str(m, "role") == Some("bot")
            && get_str(m, "kind") == Some("text")
            && truthy(m.get("turnTerminal"))
    });
    let latest_turn = path.iter().rev().find(|m| truthy(m.get("turnId")));
    let latest_outcome = path.iter().rev().find(|m| m.contains_key("turnSucceeded"));

    let untracked = truthy(path[0].get("requestCancelled"))
        || busy
        || path[1..].iter().any(|m| {
            (truthy(m.get("turnId"))
                || (get_str(m, "role") == Some("bot") && get_str(m, "kind") == Some("text")))
                && get_str(m, "requestMessageId") != Some(message_id.as_str())
        })
        || (!busy
            && !waiting
            && (path[0].get("requestPending") != Some(&Value::Bool(false))
                || !latest_terminal.is_some_and(|m| truthy(m.get("turnSucceeded")))
                || latest_turn.and_then(|m| get_str(m, "turnId"))
                    != latest_terminal.and_then(|m| get_str(m, "turnId"))
                || latest_outcome.and_then(|m| m.get("turnSucceeded"))
                    != Some(&Value::Bool(true))));
    let phase = if untracked {
        "untracked"
    } else if waiting {
        "waiting"
    } else if busy {
        "working"
    } else {
        "settled"
    };
    let slimmed: Vec<Value> = path.iter().map(|m| slim_message(m)).collect();
    let snapshot_json = json!({
        "messageId": message_id,
        "activeLeafId": active_leaf_id,
        "phase": phase,
        "activeTurnId": Value::Null,
        "executionId": Value::Null,
        "messages": slimmed,
    });
    if stringify_raw(&snapshot_json).len() > 1024 * 1024 {
        return Err(refuse(
            413,
            "Open this request in the workspace; its transcript exceeds the response limit",
        ));
    }
    Ok(GuardedSnapshot {
        message_id,
        active_leaf_id,
        phase,
        active_turn_id: None,
        execution_id: None,
        json: snapshot_json,
    })
}

/// `GET /api/bots/{id}/requests/{requestId}` (`server/index.ts:14730-14742`).
fn guarded_send_not_ported(_app: &App, _request: Incoming<'_>, _params: &[&str]) -> Answer {
    Answer::NotPorted("POST /api/bots/{id}/messages/guarded (guarded sends)".to_owned())
}

fn get_guarded_request(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let (bot_id, send_id) = (params[0], params[1]);
    if !is_request_send_id(send_id) {
        return no_route(&request);
    }
    let Some(thread_id) = param(request.query, "threadId").filter(|id| is_id(id)) else {
        return refuse(400, REQUEST_SCHEMA_ERROR);
    };
    let mut store = app.store();
    let snapshot = match guarded_request_snapshot(&mut store, bot_id, &thread_id, send_id) {
        Ok(snap) => snap,
        Err(answer) => return answer,
    };
    private_no_store(json_answer(200, snapshot.json))
}

fn opt_nullable_id(obj: &Obj, key: &str) -> Option<Option<String>> {
    match obj.get(key)? {
        Value::Null => Some(None),
        Value::String(s) if is_id(s) => Some(Some(s.clone())),
        _ => None,
    }
}

fn opt_nullable_turn_id(obj: &Obj, key: &str) -> Option<Option<String>> {
    match obj.get(key)? {
        Value::Null => Some(None),
        Value::String(s) if !s.is_empty() && utf16_len(s) <= 200 => Some(Some(s.clone())),
        _ => None,
    }
}

/// `POST /api/bots/{id}/requests/{requestId}/interrupt` (`server/index.ts:14730-14754`).
fn interrupt_guarded_request(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let (bot_id, send_id) = (params[0], params[1]);
    if !is_request_send_id(send_id) {
        return no_route(&request);
    }
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let parsed = body.as_object().and_then(|obj| {
        if obj.len() != 5 {
            return None;
        }
        let thread_id = obj
            .get("threadId")
            .and_then(Value::as_str)
            .filter(|s| is_id(s))?;
        let message_id = obj
            .get("messageId")
            .and_then(Value::as_str)
            .filter(|s| is_id(s))?;
        let expected_leaf = opt_nullable_id(obj, "expectedActiveLeafId")?;
        let expected_turn = opt_nullable_turn_id(obj, "expectedTurnId")?;
        let expected_exec = opt_nullable_id(obj, "expectedExecutionId")?;
        Some((
            thread_id.to_owned(),
            message_id.to_owned(),
            expected_leaf,
            expected_turn,
            expected_exec,
        ))
    });
    let Some((thread_id, message_id, expected_leaf, expected_turn, expected_exec)) = parsed else {
        return refuse(400, REQUEST_SCHEMA_ERROR);
    };
    let mut store = app.store();
    let snapshot = match guarded_request_snapshot(&mut store, bot_id, &thread_id, send_id) {
        Ok(snap) => snap,
        Err(answer) => return answer,
    };
    if snapshot.message_id != message_id
        || snapshot.active_leaf_id != expected_leaf
        || snapshot.active_turn_id != expected_turn
        || snapshot.execution_id != expected_exec
    {
        return private_no_store(request_conflict(
            "The request no longer owns this conversation",
        ));
    }
    let _ = snapshot.phase;
    // No live guarded directRequestOwner exists on this port (guarded sends are not ported).
    private_no_store(json_answer(
        409,
        json!({
            "error": "This continuation cannot be safely stopped from this interface",
            "code": "guarded_request_untracked",
        }),
    ))
}

fn is_fresh_start(message: &Obj) -> bool {
    get_str(message, "kind") == Some("compaction")
        && message
            .get("compaction")
            .and_then(Value::as_object)
            .and_then(|c| c.get("fresh"))
            == Some(&Value::Bool(true))
}

fn engine_session_outdated(
    store: &mut Store,
    bot_id: &str,
    thread_id: &str,
) -> Result<bool, String> {
    let Some(task) = store.task_by_thread(bot_id, thread_id).cloned() else {
        return Ok(false);
    };
    if task.get("rewound") == Some(&Value::Bool(true)) {
        return Ok(true);
    }
    let path = store.active_path(thread_id)?;
    let start = path
        .iter()
        .rposition(is_fresh_start)
        .map(|idx| idx + 1)
        .unwrap_or(0);
    let summary = path[start..]
        .iter()
        .rev()
        .find(|m| get_str(m, "kind") == Some("compaction") && m.get("compaction").is_some());
    Ok(summary.is_some_and(|m| get_str(m, "id") != get_str(&task, "appliedCompactionId")))
}

/// `POST /api/bots/{id}/active-branch` (`server/routes/bot-messages.ts:580-595`).
fn active_branch(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let bot_id = params[0];
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let raw_thread_id = body.as_object().and_then(|o| o.get("threadId"));
    let mut store = app.store();
    if let Err(answer) = require_pinned_client_thread(&store, &request, bot_id, raw_thread_id) {
        return answer;
    }
    if body.is_null() {
        return refuse(500, "Cannot read properties of null (reading 'threadId')");
    }
    let (_, thread_id) = match requested_task_bot(&store, bot_id, raw_thread_id) {
        Ok(found) => found,
        Err(answer) => return answer,
    };
    if store.thread_busy(bot_id, &thread_id) {
        return json_answer(
            409,
            json!({
                "error": "the thread is working — stop it before switching versions",
                "errorKey": "serverError.chat.busyVersion",
            }),
        );
    }
    let message_id = match body.as_object().and_then(|o| o.get("messageId")) {
        None | Some(Value::Null) => String::new(),
        Some(value) => match js_try_to_string(value) {
            Ok(s) => s,
            Err(error) => return refuse(500, error),
        },
    };
    let leaf = match store.set_active_leaf(&thread_id, &message_id) {
        Ok(Some(leaf)) => leaf,
        Ok(None) => return refuse(404, "no such message"),
        Err(error) => return failed(error),
    };
    let mut patch = Obj::new();
    patch.insert("rewound".into(), Value::Bool(true));
    if let Err(error) = store.patch_task(bot_id, &thread_id, &patch) {
        return failed(error);
    }
    json_answer(200, json!({ "activeLeafId": leaf }))
}

/// `POST /api/bots/{id}/start-fresh` (`server/routes/bot-messages.ts:497-508`,
/// `server/fresh-start.ts:19-33`).
fn start_fresh_route(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let bot_id = params[0];
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let raw_thread_id = body.as_object().and_then(|o| o.get("threadId"));
    let mut store = app.store();
    if let Err(answer) = require_pinned_client_thread(&store, &request, bot_id, raw_thread_id) {
        return answer;
    }
    let (_, thread_id) = match requested_task_bot(&store, bot_id, raw_thread_id) {
        Ok(found) => found,
        Err(answer) => return answer,
    };
    if store.thread_busy(bot_id, &thread_id) {
        return json_answer(
            409,
            json!({
                "error": "the thread is working — stop it before starting fresh",
                "errorKey": "serverError.chat.busyFresh",
            }),
        );
    }
    let Some(task) = store.task_by_thread(bot_id, &thread_id).cloned() else {
        return json_answer(
            200,
            json!({ "ok": true, "message": Value::Null, "threadId": thread_id }),
        );
    };
    let mut patch = Obj::new();
    patch.insert("rewound".into(), Value::Bool(true));
    patch.insert("resumeCursors".into(), Value::Object(Obj::new()));
    patch.insert("appliedCompactionId".into(), undefined());
    patch.insert("contextFloor".into(), undefined());
    patch.insert("lastContextModel".into(), undefined());
    if let Some(usage) = task.get("usage").and_then(Value::as_object) {
        let mut next_usage = usage.clone();
        next_usage.remove("context");
        patch.insert("usage".into(), Value::Object(next_usage));
    }
    if let Err(error) = store.patch_task(bot_id, &thread_id, &patch) {
        return failed(error);
    }
    let path = match store.active_path(&thread_id) {
        Ok(path) => path,
        Err(error) => return failed(error),
    };
    let message = match path.last() {
        Some(newest) if !is_fresh_start(newest) => {
            let folded = get_str(newest, "id").unwrap_or("").to_owned();
            let entry = obj(json!({
                "role": "bot",
                "kind": "compaction",
                "compaction": {
                    "summary": "",
                    "firstKeptId": "",
                    "foldedThroughId": folded,
                    "tokensBefore": 0,
                    "by": "person",
                    "fresh": true,
                },
            }));
            match store.append_message(&thread_id, entry) {
                Ok(saved) => clean(&Value::Object(saved)),
                Err(error) => return failed(error),
            }
        }
        _ => Value::Null,
    };
    json_answer(
        200,
        json!({ "ok": true, "message": message, "threadId": thread_id }),
    )
}

/// `POST /api/bots/{id}/context` (`server/routes/bot-messages.ts:510-523`).
fn context_breakdown(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let bot_id = params[0];
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let raw_thread_id = body.as_object().and_then(|o| o.get("threadId"));
    let mut store = app.store();
    if let Err(answer) = require_pinned_client_thread(&store, &request, bot_id, raw_thread_id) {
        return answer;
    }
    let (_, thread_id) = match requested_task_bot(&store, bot_id, raw_thread_id) {
        Ok(found) => found,
        Err(answer) => return answer,
    };
    let stale = match engine_session_outdated(&mut store, bot_id, &thread_id) {
        Ok(stale) => stale,
        Err(error) => return failed(error),
    };
    if !stale && app.sessions.has_idle_session(&thread_id) {
        return Answer::NotPorted(
            "contextBreakdown on a live CLI engine session (POST /api/bots/{id}/context) is not ported"
                .to_owned(),
        );
    }
    json_answer(
        200,
        json!({ "threadId": thread_id, "breakdown": Value::Null }),
    )
}

/// `POST /api/bots/{id}/compact` (`server/routes/bot-messages.ts:484-495`).
fn compact_thread(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let bot_id = params[0];
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let raw_thread_id = body.as_object().and_then(|o| o.get("threadId"));
    let store = app.store();
    if let Err(answer) = require_pinned_client_thread(&store, &request, bot_id, raw_thread_id) {
        return answer;
    }
    let (_, thread_id) = match requested_task_bot(&store, bot_id, raw_thread_id) {
        Ok(found) => found,
        Err(answer) => return answer,
    };
    if store.thread_busy(bot_id, &thread_id) {
        return json_answer(
            409,
            json!({
                "error": "this thread is already working — interrupt it first",
                "code": "thread_busy",
            }),
        );
    }
    Answer::NotPorted(
        "compacting conversation context (POST /api/bots/{id}/compact) is not ported".to_owned(),
    )
}

fn clean_followup_app_name(raw: &str) -> Option<String> {
    let mut collapsed = String::with_capacity(raw.len());
    let mut in_ws = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !in_ws && !collapsed.is_empty() {
                collapsed.push(' ');
                in_ws = true;
            }
        } else {
            collapsed.push(ch);
            in_ws = false;
        }
    }
    if collapsed.ends_with(' ') {
        collapsed.pop();
    }
    let len = utf16_len(&collapsed);
    (1..=60).contains(&len).then_some(collapsed)
}

fn format_en_conjunction(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [a] => a.clone(),
        [a, b] => format!("{a} and {b}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

fn english_followup(ai: &str, apps: &[String], bots: usize, routines: usize) -> String {
    if ai != "own" {
        return if ai == "none" {
            "I looked around. Before I can do real work, I need an AI to think with. Sign in with an account you already have, like Claude or ChatGPT, and I'll take it from there.".to_owned()
        } else {
            "I looked around. For now I'm thinking with a free backup model. Sign in with an account you already have, like Claude or ChatGPT, and I'll take it from there.".to_owned()
        };
    }
    let found = "I looked around and nothing's waiting on you yet.";
    if !apps.is_empty() {
        let mut shown: Vec<String> = apps.iter().take(FOLLOWUP_APP_NAMES).cloned().collect();
        let rest = apps.len().saturating_sub(shown.len());
        if rest > 0 {
            shown.push(format!("{rest} more"));
        }
        return format!(
            "{found} I can already use {}. Hand me whatever's on your plate today, or ask me to set up a bot for something you do every week.",
            format_en_conjunction(&shown)
        );
    }
    let middle = if bots == 0 && routines == 0 {
        "There's no unfinished work, no other bots or routines, and no apps are connected so far."
            .to_owned()
    } else {
        let bots_text = match bots {
            0 => "no other bots".to_owned(),
            1 => "1 other bot".to_owned(),
            n => format!("{n} other bots"),
        };
        let routines_text = match routines {
            0 => "no routines".to_owned(),
            1 => "1 routine".to_owned(),
            n => format!("{n} routines"),
        };
        format!("You have {bots_text} and {routines_text}, and no apps are connected so far.")
    };
    format!(
        "{found} {middle} If you'd like me to keep an eye on your day, I can connect your email and calendar so I can flag what matters each morning. Just say the word, or hand me whatever's on your plate today."
    )
}

fn count_enabled_routines(data_dir: &std::path::Path, bot_ids: &HashSet<&str>) -> usize {
    let Ok(text) = std::fs::read_to_string(data_dir.join("routines.json")) else {
        return 0;
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text) else {
        return 0;
    };
    items
        .iter()
        .filter(|item| {
            item.get("enabled") == Some(&Value::Bool(true))
                && item
                    .get("botId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| bot_ids.contains(id))
        })
        .count()
}

/// `POST /api/bots/{id}/helper-followup` (`server/routes/bot-messages.ts:469-483`,
/// `server/helper-followup.ts`).
fn helper_followup_route(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let bot_id = params[0];
    let mut store = app.store();
    let Some(bot) = store.bot(bot_id).cloned() else {
        return json_answer(
            404,
            json!({ "error": "no such MausBot", "errorKey": "serverError.setup.mausbotMissing" }),
        );
    };
    if !truthy(bot.get("defaultBot")) || truthy(bot.get("hidden")) {
        return json_answer(
            404,
            json!({ "error": "no such MausBot", "errorKey": "serverError.setup.mausbotMissing" }),
        );
    }
    let person = bot
        .get("defaultBot")
        .and_then(Value::as_object)
        .and_then(|d| get_str(d, "person"))
        .map(|s| trim(s).to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let allowed = match person {
        None => request.is_admin,
        Some(_) => false,
    };
    if !allowed {
        return json_answer(
            403,
            json!({
                "error": "only MausBot's own person can do this",
                "errorKey": "serverError.setup.mausbotOwnerOnly",
            }),
        );
    }
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let parsed = body.as_object().and_then(|obj| {
        let ai = match obj.get("ai").and_then(Value::as_str) {
            Some(v @ ("own" | "backup" | "none")) => v,
            _ => return None,
        };
        let thread_id = match obj.get("threadId") {
            None => None,
            Some(Value::String(id)) if is_id(id) => Some(id.clone()),
            Some(_) => return None,
        };
        let apps = match obj.get("apps") {
            None => Vec::new(),
            Some(Value::Array(items)) if items.len() <= 20 => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let s = item.as_str()?;
                    out.push(clean_followup_app_name(s)?);
                }
                out
            }
            Some(_) => return None,
        };
        Some((ai.to_owned(), apps, thread_id))
    });
    let Some((ai, raw_apps, req_thread)) = parsed else {
        return refuse(400, "body must be { ai, apps?, threadId? }");
    };
    let thread_id =
        req_thread.unwrap_or_else(|| get_str(&bot, "threadId").unwrap_or("").to_owned());
    if store
        .bot_by_thread(&thread_id)
        .and_then(|b| get_str(b, "id"))
        != Some(bot_id)
    {
        return refuse(404, "no such conversation");
    }
    let transcript = match store.messages_for(&thread_id) {
        Ok(msgs) => msgs.clone(),
        Err(error) => return failed(error),
    };
    if !transcript.iter().any(|m| truthy(m.get("helperIntro"))) {
        return json_answer(
            409,
            json!({
                "error": "this conversation has no intro to follow up",
                "errorKey": "serverError.setup.noIntroToFollowUp",
            }),
        );
    }
    if let Some(existing) = transcript.iter().find(|m| truthy(m.get("helperFollowup"))) {
        return json_answer(
            200,
            json!({ "message": clean(&Value::Object(existing.clone())) }),
        );
    }
    let mut seen_apps = HashSet::new();
    let apps: Vec<String> = raw_apps
        .into_iter()
        .filter(|a| seen_apps.insert(a.clone()))
        .collect();
    let other_ids: Vec<&str> = store
        .bots
        .iter()
        .filter_map(|b| {
            let id = get_str(b, "id")?;
            (id != bot_id
                && !truthy(b.get("hidden"))
                && !truthy(b.get("defaultBot"))
                && !truthy(b.get("movedTo")))
            .then_some(id)
        })
        .collect();
    let mut theirs: HashSet<&str> = other_ids.iter().copied().collect();
    theirs.insert(bot_id);
    let bots_count = other_ids.len();
    let routines_count = count_enabled_routines(app.data_dir(), &theirs);
    let text = english_followup(&ai, &apps, bots_count, routines_count);
    let entry = obj(json!({
        "role": "bot",
        "kind": "text",
        "text": text,
        "helperFollowup": {
            "ai": ai,
            "apps": apps,
            "bots": bots_count,
            "routines": routines_count,
        },
    }));
    match store.append_message(&thread_id, entry) {
        Ok(saved) => json_answer(201, json!({ "message": clean(&Value::Object(saved)) })),
        Err(error) => failed(error),
    }
}

/// `POST /api/bots/{id}/messages/{messageId}/edit` (`server/routes/bot-messages.ts:525-578`).
fn edit_message(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let (bot_id, message_id) = (params[0], params[1]);
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let raw_thread_id = body.as_object().and_then(|o| o.get("threadId"));
    let mut store = app.store();
    if let Err(answer) = require_pinned_client_thread(&store, &request, bot_id, raw_thread_id) {
        return answer;
    }
    if body.is_null() {
        return refuse(500, "Cannot read properties of null (reading 'threadId')");
    }
    let (_, thread_id) = match requested_task_bot(&store, bot_id, raw_thread_id) {
        Ok(found) => found,
        Err(answer) => return answer,
    };
    let raw_text = body.as_object().and_then(|o| o.get("text"));
    let text = match raw_text {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) if s.contains('\0') => {
            return refuse(400, "text must not contain a null byte");
        }
        Some(Value::String(s)) => trim(s),
        Some(_) => return refuse(400, "text must be a string"),
    };
    if text.is_empty() {
        return refuse(400, "text required");
    }
    let messages = match store.messages_for(&thread_id) {
        Ok(msgs) => msgs.clone(),
        Err(error) => return failed(error),
    };
    let Some(source) = messages
        .iter()
        .find(|m| get_str(m, "id") == Some(message_id))
    else {
        return refuse(404, "only user messages can be edited");
    };
    if get_str(source, "role") != Some("user") || get_str(source, "kind") != Some("text") {
        return refuse(404, "only user messages can be edited");
    }
    let send_id = match parse_send_id(body.as_object().and_then(|o| o.get("sendId"))) {
        Ok(id) => id,
        Err(error) => return refuse(error.status.unwrap_or(400), &error.message),
    };
    if let Some(ref send_id) = send_id {
        let wire_msgs: Vec<Value> = messages.iter().cloned().map(Value::Object).collect();
        let source_reply = get_str(source, "replyToId");
        match accepted_send_match(&wire_msgs, send_id, text, source_reply, None) {
            AcceptedSend::Conflict => {
                return refuse(409, "sendId already belongs to another message");
            }
            AcceptedSend::Match(matched) => {
                let matched_parent = matched.get("parentId").and_then(Value::as_str);
                let source_parent = get_str(source, "parentId");
                if matched_parent != source_parent {
                    return refuse(409, "sendId already belongs to another message");
                }
                return json_answer(202, json!({ "ok": true, "message": clean(matched) }));
            }
            AcceptedSend::None => {}
        }
    }
    if store.thread_busy(bot_id, &thread_id) {
        return json_answer(
            409,
            json!({
                "error": "the thread is working — stop it before editing",
                "errorKey": "serverError.chat.busyEdit",
            }),
        );
    }
    Answer::NotPorted(
        "editing a message to start a branched turn (POST /api/bots/{id}/messages/{messageId}/edit) is not ported"
            .to_owned(),
    )
}

/// `DELETE /api/bots/{id}/queue/{queueId}` (`server/routes/bot-messages.ts:373-387`).
fn delete_queued_message(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let (bot_id, queue_id) = (params[0], params[1]);
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let raw_thread_id = body.as_object().and_then(|o| o.get("threadId"));
    let store = app.store();
    if let Err(answer) = require_pinned_client_thread(&store, &request, bot_id, raw_thread_id) {
        return answer;
    }
    let (_, thread_id) = match requested_task_bot(&store, bot_id, raw_thread_id) {
        Ok(found) => found,
        Err(answer) => return answer,
    };
    if !app.cancel_queued_message(&store, bot_id, &thread_id, queue_id) {
        return refuse(404, "no such queued message");
    }
    json_answer(200, json!({ "ok": true }))
}

/// `POST /api/bots/{id}/queue/{queueId}/steer` (`server/routes/bot-messages.ts:389-467`):
/// promotes a thread's queued messages into its live running turn without interrupting it.
async fn steer_queued_message(
    app: &Arc<App>,
    request: Incoming<'_>,
    bot_id: &str,
    queue_id: &str,
) -> Answer {
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let raw_thread_id = body.as_object().and_then(|o| o.get("threadId"));
    let (thread_id, held_items, busy_at_start) = {
        let store = app.store();
        if let Err(answer) = require_pinned_client_thread(&store, &request, bot_id, raw_thread_id) {
            return answer;
        }
        let (_, thread_id) = match requested_task_bot(&store, bot_id, raw_thread_id) {
            Ok(found) => found,
            Err(answer) => return answer,
        };
        let Some(held_items) = app.hold_steered_queue(&store, bot_id, &thread_id, queue_id) else {
            return refuse(404, "no such queued message");
        };
        let busy_at_start = store.thread_busy(bot_id, &thread_id);
        (thread_id, held_items, busy_at_start)
    };

    let prompt = held_items
        .iter()
        .map(|item| item.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let steered = if busy_at_start {
        app.sessions.steer(&thread_id, &prompt).await
    } else {
        false
    };

    let mut store = app.store();
    let bot_exists = store.bot(bot_id).is_some();
    let task_exists = store.task_by_thread(bot_id, &thread_id).is_some();
    let current_busy = bot_exists && task_exists && store.thread_busy(bot_id, &thread_id);
    if steered && current_busy {
        let mut messages = Vec::with_capacity(held_items.len());
        let mut last_asked_at: Option<i64> = None;
        for item in &held_items {
            let mut line = obj(json!({ "role": "user", "kind": "text", "text": item.text }));
            line.insert(
                "replyToId".into(),
                item.reply_to_id
                    .clone()
                    .map_or_else(undefined, Value::String),
            );
            line.insert(
                "sendId".into(),
                item.send_id.clone().map_or_else(undefined, Value::String),
            );
            line.insert("queueId".into(), Value::String(item.id.clone()));
            line.insert(
                "peerAsk".into(),
                item.peer_ask.clone().unwrap_or_else(undefined),
            );
            line.insert("steered".into(), Value::Bool(true));
            line.insert(
                "sender".into(),
                item.sender.clone().unwrap_or_else(undefined),
            );
            let saved = match store.append_message(&thread_id, line) {
                Ok(saved) => saved,
                Err(error) => return failed(error),
            };
            if !item.unattended && item.peer_ask.is_none() {
                last_asked_at = Some(get_i64(&saved, "at").unwrap_or_else(now_ms));
            }
            messages.push(clean(&Value::Object(saved)));
        }
        if let Some(at) = last_asked_at
            && let Err(error) = store.set_task_asked_at(bot_id, &thread_id, at)
        {
            return failed(error);
        }
        let queue_ids: Vec<String> = held_items.iter().map(|item| item.id.clone()).collect();
        return json_answer(
            200,
            json!({
                "ok": true,
                "steered": true,
                "threadId": thread_id,
                "messages": messages,
                "queueIds": queue_ids,
            }),
        );
    }

    app.restore_held_steered_queue(&store, &thread_id, held_items);
    if bot_exists && task_exists && !current_busy {
        crate::turn::drain_queued_sends(app, &mut store);
    }
    json_answer(
        200,
        json!({ "ok": true, "queued": true, "threadId": thread_id }),
    )
}

fn read_helper_suggestion_state(path: &std::path::Path) -> Value {
    let empty = json!({ "version": 1, "offers": [] });
    let Ok(text) = std::fs::read_to_string(path) else {
        return empty;
    };
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) else {
        return empty;
    };
    if obj.get("version") != Some(&json!(1)) {
        return empty;
    }
    let Some(offers) = obj.get("offers").and_then(Value::as_array) else {
        return empty;
    };
    if offers.len() > MAX_OFFERS {
        return empty;
    }
    let offers_ok = offers.iter().all(|item| {
        let Some(o) = item.as_object() else {
            return false;
        };
        let at_ok = o
            .get("at")
            .and_then(Value::as_f64)
            .is_some_and(|v| v.is_finite() && v >= 0.0);
        let t_ok = o
            .get("threadId")
            .and_then(Value::as_str)
            .is_some_and(|s| utf16_len(s) <= 512);
        let m_ok = o
            .get("messageId")
            .and_then(Value::as_str)
            .is_some_and(|s| utf16_len(s) <= 512);
        let inbox_ok = match o.get("inbox") {
            None => true,
            Some(Value::String(s)) => utf16_len(s) <= 320,
            Some(_) => false,
        };
        at_ok && t_ok && m_ok && inbox_ok
    });
    if !offers_ok {
        return empty;
    }
    Value::Object(obj)
}

/// `POST /api/helpers/suggestion/not-now` (`server/routes/helper-suggestion.ts`,
/// `server/host/helper-suggestion.ts:82-92`).
fn helper_suggestion_not_now(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match read_body_limited(request.body_slice(), HELPER_SUGGESTION_BODY_LIMIT) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let thread_id = body
        .as_object()
        .and_then(|o| o.get("threadId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let message_id = body
        .as_object()
        .and_then(|o| o.get("messageId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_id(thread_id) || thread_id.len() > 128 || !is_id(message_id) || message_id.len() > 128 {
        return refuse(400, "threadId and messageId are required");
    }
    let state_path = app.data_dir().join(SUGGESTION_FILE);
    let mut state = read_helper_suggestion_state(&state_path);
    let has_offer = state
        .get("offers")
        .and_then(Value::as_array)
        .is_some_and(|offers| {
            offers.iter().any(|o| {
                o.get("threadId").and_then(Value::as_str) == Some(thread_id)
                    && o.get("messageId").and_then(Value::as_str) == Some(message_id)
            })
        });
    let mut store = app.store();
    let has_row = if has_offer {
        store.messages_for(thread_id).ok().is_some_and(|msgs| {
            msgs.iter()
                .any(|m| get_str(m, "id") == Some(message_id) && truthy(m.get("setupSuggestion")))
        })
    } else {
        false
    };
    if !has_offer || !has_row {
        return json_answer(
            404,
            json!({
                "error": "There is no such suggestion.",
                "errorKey": "serverError.helper.missing",
            }),
        );
    }
    if !request.is_admin {
        return json_answer(
            403,
            json!({
                "error": "Only the owner can answer this.",
                "errorKey": "serverError.helper.ownerOnly",
            }),
        );
    }
    let mut seen = HashSet::new();
    let mut known = Vec::new();
    if let Some(offers) = state.get("offers").and_then(Value::as_array) {
        for offer in offers {
            if let Some(inbox) = offer.get("inbox").and_then(Value::as_str) {
                let lower = inbox.to_ascii_lowercase();
                if seen.insert(lower.clone()) && known.len() < 20 {
                    known.push(lower);
                }
            }
        }
    }
    if let Some(obj) = state.as_object_mut() {
        obj.insert("notNow".into(), json!({ "at": now_ms(), "inboxes": known }));
    }
    let _ = write_atomic_mode(&state_path, &format!("{}\n", stringify_raw(&state)), 0o600);
    let mut patch = Obj::new();
    patch.insert(
        "setupSuggestion".into(),
        json!({ "kind": "helperKey", "answer": "notNow" }),
    );
    if let Err(error) = store.patch_message(thread_id, message_id, patch) {
        return failed(error);
    }
    json_answer(200, json!({ "ok": true }))
}
