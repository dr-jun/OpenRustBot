//! Room / group channel routes (`server/routes/groups.ts`, `server/routes/group-order.ts`,
//! `server/routes/channels.ts`, F09).
//!
//! Because `owned.rs` claims only data directories whose `groups.json` is empty, no room exists on
//! a place Rust owns yet. Every validation, authorization, visibility, and missing-room path
//! matches the original verbatim; creating a room (`POST /api/groups`) after every validation check
//! passes returns `501` (`Answer::NotPorted`) before mutating state.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::js::{get_str, trim, truthy, utf16_len};
use crate::profile::fits_on_one_line;
use crate::turn::App;
use crate::visibility::{VisibleSet, same_audience};

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::team_context::js_try_to_string;
use super::{Answer, Incoming, is_id, json_answer, read_body, refuse};

const INVALID_GROUP_ORDER: &str = "groupIds must be a non-empty array of distinct room ids";
const MAX_BULK_DELETE_THREADS: usize = 500;
const MAX_BULLETIN_CHARS: usize = 12_000;
const CLIENT_GROUP_PATCH_FIELDS: &[&str] = &[
    "name",
    "bulletin",
    "unread",
    "pinnedMessageId",
    "section",
    "turnTimeoutMinutes",
];

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "POST /api/groups",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(create_group),
    },
    RouteSpec {
        label: "PUT /api/groups/order",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Lit("order")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(reorder_groups),
    },
    RouteSpec {
        label: "PATCH /api/groups/{id}/setup",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Id, Seg::Lit("setup")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(no_such_room),
    },
    RouteSpec {
        label: "POST /api/groups/{id}/tasks/{thread}/forks",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("groups"),
            Seg::Id,
            Seg::Lit("tasks"),
            Seg::Id,
            Seg::Lit("forks"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(no_such_conversation),
    },
    RouteSpec {
        label: "POST /api/groups/{id}/tasks",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Id, Seg::Lit("tasks")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(read_body_then_no_such_channel),
    },
    RouteSpec {
        label: "POST /api/groups/{id}/tasks/delete",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("groups"),
            Seg::Id,
            Seg::Lit("tasks"),
            Seg::Lit("delete"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(bulk_delete_group_tasks),
    },
    RouteSpec {
        label: "POST /api/groups/{id}/tasks/{thread}",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Id, Seg::Lit("tasks"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(no_such_channel),
    },
    RouteSpec {
        label: "PATCH /api/groups/{id}/tasks/{thread}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Id, Seg::Lit("tasks"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(read_body_then_no_such_channel),
    },
    RouteSpec {
        label: "DELETE /api/groups/{id}/tasks/{thread}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Id, Seg::Lit("tasks"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(no_such_channel),
    },
    RouteSpec {
        label: "PATCH /api/groups/{id}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(patch_group),
    },
    RouteSpec {
        label: "POST /api/groups/{id}/read",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Id, Seg::Lit("read")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(no_such_room),
    },
    RouteSpec {
        label: "DELETE /api/groups/{id}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(no_such_room),
    },
    RouteSpec {
        label: "POST /api/groups/{id}/messages",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Id, Seg::Lit("messages")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(post_group_message),
    },
    RouteSpec {
        label: "DELETE /api/groups/{id}/queue/{queueId}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Id, Seg::Lit("queue"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(no_such_group),
    },
    RouteSpec {
        label: "POST /api/groups/{id}/queue/{queueId}/steer",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("groups"),
            Seg::Id,
            Seg::Lit("queue"),
            Seg::Id,
            Seg::Lit("steer"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(steer_group_queue),
    },
    RouteSpec {
        label: "POST /api/groups/{id}/members/{botId}/compact",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("groups"),
            Seg::Id,
            Seg::Lit("members"),
            Seg::Id,
            Seg::Lit("compact"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(no_such_room),
    },
    RouteSpec {
        label: "POST /api/groups/{id}/interrupt",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Id, Seg::Lit("interrupt")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(no_such_room),
    },
];

fn no_such_room(_app: &App, _request: Incoming<'_>, _params: &[&str]) -> Answer {
    refuse(404, "no such room")
}

fn no_such_group(_app: &App, _request: Incoming<'_>, _params: &[&str]) -> Answer {
    refuse(404, "no such group")
}

fn no_such_channel(_app: &App, _request: Incoming<'_>, _params: &[&str]) -> Answer {
    refuse(404, "no such channel")
}

fn no_such_conversation(_app: &App, _request: Incoming<'_>, _params: &[&str]) -> Answer {
    refuse(404, "no such conversation")
}

fn read_body_then_no_such_channel(_app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    if let Err(answer) = read_body(request.body_slice()) {
        return answer;
    }
    refuse(404, "no such channel")
}

/// `checkedGroupResponder(value, memberIds)` (`server/routes/groups.ts:23-42`).
fn checked_group_responder(value: Option<&Value>, member_ids: &[String]) -> bool {
    let Some(obj) = value.and_then(Value::as_object) else {
        return false;
    };
    match obj.get("kind").and_then(Value::as_str) {
        Some("everyone" | "mentions") => true,
        Some("auto") => match obj.get("fallbackBotId") {
            None | Some(Value::Null) => true,
            Some(Value::String(id)) => member_ids.iter().any(|m| m == id),
            Some(_) => false,
        },
        Some("member") => obj
            .get("botId")
            .and_then(Value::as_str)
            .is_some_and(|id| member_ids.iter().any(|m| m == id)),
        _ => false,
    }
}

/// `clientGroupPatchViolation(body)` (`server/request-auth.ts:581-585`).
fn client_group_patch_violation(body: &Value) -> Option<&str> {
    let Some(obj) = body.as_object() else {
        return Some("body");
    };
    obj.keys()
        .find(|key| !CLIENT_GROUP_PATCH_FIELDS.contains(&key.as_str()))
        .map(String::as_str)
}

/// `POST /api/groups` (`server/routes/groups.ts:51-59`, `createChannel` in `server/index.ts:3516`).
fn create_group(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let store = app.store();
    let visible = VisibleSet::new(&store.bots, request.viewer.clone());
    if let Some(member_ids) = body
        .as_object()
        .and_then(|obj| obj.get("memberIds"))
        .and_then(Value::as_array)
        && let Some(hidden) = member_ids.iter().find_map(|item| {
            let id = item.as_str()?;
            let bot = store.bot(id)?;
            (!visible.bot(bot)).then_some(id)
        })
    {
        return refuse(400, &format!("unknown channel member: {hidden}"));
    }
    let Some(obj) = body.as_object() else {
        return refuse(400, "channel must be a JSON object");
    };
    // `checkedMemberIds` (`server/index.ts:2707-2724`).
    let Some(raw_members) = obj.get("memberIds").and_then(Value::as_array) else {
        return refuse(400, "memberIds must be a list of bot IDs");
    };
    for item in raw_members {
        let valid = item.as_str().is_some_and(|id| {
            !trim(id).is_empty() && (store.bot(id).is_some() || id.starts_with("link-"))
        });
        if !valid {
            return match js_try_to_string(item) {
                Ok(text) => refuse(400, &format!("unknown channel member: {text}")),
                Err(error) => refuse(500, error),
            };
        }
    }
    let mut seen = HashSet::new();
    let mut member_ids = Vec::new();
    for item in raw_members {
        if let Some(id) = item.as_str()
            && seen.insert(id)
            && store.bot(id).is_some()
        {
            member_ids.push(id.to_owned());
        }
    }
    if member_ids.is_empty() {
        return refuse(400, "a channel needs at least one bot");
    }
    if member_ids
        .iter()
        .all(|id| store.bot(id).is_some_and(|b| truthy(b.get("hidden"))))
    {
        return refuse(
            400,
            "a channel needs at least one active bot — every member given is archived",
        );
    }
    // `roomAudienceConflict(memberIds)` (`server/index.ts:1179-1191`).
    let members: Vec<_> = member_ids.iter().filter_map(|id| store.bot(id)).collect();
    for added in &members {
        let added_id = get_str(added, "id").unwrap_or("");
        if let Some(other) = members.iter().find(|bot| {
            get_str(bot, "id").unwrap_or("") != added_id
                && !same_audience(bot.get("visibility"), added.get("visibility"))
        }) {
            let added_name = get_str(added, "name").unwrap_or("");
            let other_name = get_str(other, "name").unwrap_or("");
            return refuse(
                400,
                &format!(
                    "Bots in one room must be visible to the same people. {added_name} and {other_name} are not: give them the same visibility first, or use separate rooms."
                ),
            );
        }
    }
    let name = match obj.get("name") {
        None => {
            let first = get_str(members[0], "name").unwrap_or("");
            format!("{first} & co.")
        }
        Some(Value::String(text)) => {
            let trimmed = trim(text);
            if trimmed.is_empty() {
                let first = get_str(members[0], "name").unwrap_or("");
                format!("{first} & co.")
            } else {
                trimmed.to_owned()
            }
        }
        Some(_) => return refuse(400, "channel name must be a string"),
    };
    if utf16_len(&name) > 100 {
        return refuse(400, "channel name must be at most 100 characters");
    }
    if !fits_on_one_line(&name) {
        return json_answer(
            400,
            json!({
                "error": "room name must fit on one line",
                "errorKey": "serverError.room.nameOneLine",
            }),
        );
    }
    if let Some(section) = obj.get("section")
        && !section.is_null()
    {
        let Some(text) = section.as_str() else {
            return refuse(400, "context must be a string");
        };
        let trimmed = trim(text);
        if !trimmed.is_empty() && utf16_len(trimmed) > 60 {
            return refuse(400, "context must be at most 60 characters");
        }
    }
    if let Some(setup) = obj.get("setup") {
        let Some(setup_obj) = setup.as_object() else {
            return refuse(400, "setup must be an object");
        };
        let Some(bulletin) = setup_obj.get("bulletin").and_then(Value::as_str) else {
            return refuse(400, "setup.bulletin must be a string");
        };
        if utf16_len(bulletin) > MAX_BULLETIN_CHARS {
            return refuse(400, "setup.bulletin must be at most 12000 characters");
        }
        if !checked_group_responder(setup_obj.get("defaultResponder"), &member_ids) {
            return refuse(400, "invalid setup.defaultResponder");
        }
    }
    Answer::NotPorted(
        "creating a room (POST /api/groups): rooms are not kept in the Rust store yet".to_owned(),
    )
}

/// `PUT /api/groups/order` (`server/routes/group-order.ts`).
fn reorder_groups(_app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let group_ids = body
        .as_object()
        .filter(|obj| obj.keys().all(|k| k == "groupIds"))
        .and_then(|obj| obj.get("groupIds"))
        .and_then(Value::as_array);
    let Some(ids) = group_ids else {
        return refuse(400, INVALID_GROUP_ORDER);
    };
    if ids.is_empty() {
        return refuse(400, INVALID_GROUP_ORDER);
    }
    let mut seen = HashSet::with_capacity(ids.len());
    for item in ids {
        let Some(id) = item.as_str().filter(|s| !s.is_empty()) else {
            return refuse(400, INVALID_GROUP_ORDER);
        };
        if !seen.insert(id) {
            return refuse(400, INVALID_GROUP_ORDER);
        }
    }
    // No rooms exist on an owned place (`groups.json == []`), so the first id is unknown.
    let first = ids[0].as_str().unwrap_or("");
    refuse(400, &format!("unknown room: {first}"))
}

/// `POST /api/groups/{id}/tasks/delete` (`server/routes/channels.ts:191-209`).
fn bulk_delete_group_tasks(_app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let Some(obj) = body.as_object() else {
        return refuse(400, "body must be a JSON object");
    };
    let ids = obj.get("threadIds").and_then(Value::as_array);
    let valid = ids.is_some_and(|list| {
        !list.is_empty()
            && list.len() <= MAX_BULK_DELETE_THREADS
            && list
                .iter()
                .all(|item| item.as_str().is_some_and(|id| !id.is_empty()))
    });
    if !valid {
        return refuse(
            400,
            &format!("threadIds must be 1-{MAX_BULK_DELETE_THREADS} thread ids"),
        );
    }
    refuse(404, "no such channel")
}

/// `PATCH /api/groups/{id}` (`server/routes/channels.ts:288-308`).
fn patch_group(_app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    if request.is_paired_session
        && !request.is_admin
        && let Some(field) = client_group_patch_violation(&body)
    {
        return refuse(
            403,
            &format!(
                "forbidden: this session may rename or mark a room, not change \"{field}\" (needs the admin scope)"
            ),
        );
    }
    if !body.is_object() {
        return refuse(400, "body must be a JSON object");
    }
    refuse(404, "no such room")
}

/// `POST /api/groups/{id}/messages` (`server/routes/channels.ts:356-367`).
fn post_group_message(_app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    let Some(obj) = body.as_object() else {
        return refuse(400, "body must be a JSON object");
    };
    let text = match obj.get("text") {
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
    refuse(404, "no such group")
}

/// `POST /api/groups/{id}/queue/{queueId}/steer` (`server/routes/channels.ts:494-505`).
fn steer_group_queue(_app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match read_body(request.body_slice()) {
        Ok(value) => value,
        Err(answer) => return answer,
    };
    if !body.is_null() && !body.is_object() {
        return refuse(400, "body must be a JSON object");
    }
    if let Some(thread_id) = body
        .as_object()
        .and_then(|obj| obj.get("threadId"))
        .and_then(Value::as_str)
        && !is_id(thread_id)
    {
        return refuse(400, "threadId must be a task id");
    }
    refuse(404, "no such room")
}
