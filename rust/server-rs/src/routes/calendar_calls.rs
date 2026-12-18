//! Calendar call routes (`server/index.ts:14452-14491`, feature F28):
//!
//! - `GET /api/calendar-calls`
//! - `POST /api/calendar-calls`
//! - `POST /api/calendar-calls/{id}/room`
//! - `PATCH /api/calendar-calls/{id}`
//! - `DELETE /api/calendar-calls/{id}`
//! - Any other method on these paths: the original's fall-through `404 no route`.
//!
//! Not ported: a call with two or more bots (its room, see [`crate::calendar_calls`]).

use serde_json::{Value, json};

use crate::calendar_calls::CallRefusal;
use crate::js::now_ms;
use crate::turn::App;
use crate::visibility::same_audience;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer, read_body, refuse};

const NO_SUCH_CALL: &str = "no such scheduled call";

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/calendar-calls",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("calendar-calls")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(list_calls),
    },
    RouteSpec {
        label: "POST /api/calendar-calls",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("calendar-calls")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(create_call),
    },
    RouteSpec {
        label: "ANY /api/calendar-calls",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("calendar-calls")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(no_route),
    },
    RouteSpec {
        label: "POST /api/calendar-calls/{id}/room",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("calendar-calls"), Seg::Id, Seg::Lit("room")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(open_room),
    },
    RouteSpec {
        label: "ANY /api/calendar-calls/{id}/room",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("calendar-calls"), Seg::Id, Seg::Lit("room")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(no_route),
    },
    RouteSpec {
        label: "PATCH /api/calendar-calls/{id}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("calendar-calls"), Seg::Id]),
        paired_allowed: false,
        handler: RouteHandler::Sync(update_call),
    },
    RouteSpec {
        label: "DELETE /api/calendar-calls/{id}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("calendar-calls"), Seg::Id]),
        paired_allowed: false,
        handler: RouteHandler::Sync(delete_call),
    },
    RouteSpec {
        label: "ANY /api/calendar-calls/{id}",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("calendar-calls"), Seg::Id]),
        paired_allowed: false,
        handler: RouteHandler::Sync(no_route),
    },
];

/// The original's fall-through answer for a path no route takes.
pub(super) fn no_route(_app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    refuse(
        404,
        &format!("no route: {} {}", request.method, request.path),
    )
}

fn list_calls(app: &App, _request: Incoming<'_>, _params: &[&str]) -> Answer {
    json_answer(200, json!({ "calls": app.calendar_calls().list() }))
}

/// `calendarAudienceConflict(body)` (`server/index.ts:1179-1197`): bots in one room must be seen by
/// the same people.
fn audience_conflict(store: &crate::store::Store, body: &Value) -> Option<String> {
    let ids = body.as_object()?.get("botIds")?.as_array()?;
    if ids.len() < 2 || !ids.iter().all(Value::is_string) {
        return None;
    }
    let members: Vec<&crate::js::Obj> = ids
        .iter()
        .filter_map(|id| store.bot(id.as_str().unwrap_or("")))
        .collect();
    let id_of = |bot: &crate::js::Obj| bot.get("id").and_then(Value::as_str).map(str::to_owned);
    let name_of =
        |bot: &crate::js::Obj| crate::js_text::to_string(bot.get("name").unwrap_or(&Value::Null));
    for added in &members {
        let other = members.iter().find(|bot| {
            id_of(bot) != id_of(added)
                && !same_audience(bot.get("visibility"), added.get("visibility"))
        });
        if let Some(other) = other {
            return Some(format!(
                "Bots in one room must be visible to the same people. {} and {} are not: give them the same visibility first, or use separate rooms.",
                name_of(added),
                name_of(other)
            ));
        }
    }
    None
}

fn refused(refusal: CallRefusal) -> Answer {
    match refusal {
        CallRefusal::Invalid(error) => refuse(400, &error),
        CallRefusal::NotPorted(what) => Answer::NotPorted(what),
    }
}

fn create_call(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    // Every error of the route, the body's own included, is answered with 400.
    let body = match read_body(request.body_slice()) {
        Ok(body) => body,
        Err(Answer::Json(_, error)) => return Answer::Json(400, error),
        Err(answer) => return answer,
    };
    let store = app.store();
    if let Some(conflict) = audience_conflict(&store, &body) {
        return refuse(400, &conflict);
    }
    let exists = |id: &str| store.bot(id).is_some();
    let now = now_ms() as f64;
    let mut calls = app.calendar_calls();
    let created = calls.create(&body, &exists, now, &app.time_zone);
    drop(store);
    match created {
        Ok(call) => {
            let answer = json_answer(201, json!({ "call": call }));
            if let Err(error) = calls.tick(now_ms() as f64, &app.time_zone) {
                eprintln!("calendar calls: a scheduler pass failed {error}");
            }
            drop(calls);
            app.wake_calendar_calls();
            answer
        }
        Err(refusal) => refused(refusal),
    }
}

fn open_room(app: &App, _request: Incoming<'_>, params: &[&str]) -> Answer {
    let calls = app.calendar_calls();
    let Some(call) = calls.get(params[0]) else {
        return refuse(404, NO_SUCH_CALL);
    };
    let bots = call
        .get("botIds")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if bots < 2 {
        return refuse(400, "single-bot events open that bot's chat directly");
    }
    Answer::NotPorted("the room of a scheduled call with two or more bots".to_owned())
}

fn update_call(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let id = params[0];
    if app.calendar_calls().get(id).is_none() {
        return refuse(404, NO_SUCH_CALL);
    }
    let body = match read_body(request.body_slice()) {
        Ok(body) => body,
        Err(Answer::Json(_, error)) => return Answer::Json(400, error),
        Err(answer) => return answer,
    };
    let store = app.store();
    if let Some(conflict) = audience_conflict(&store, &body) {
        return refuse(400, &conflict);
    }
    let exists = |id: &str| store.bot(id).is_some();
    let now = now_ms() as f64;
    let mut calls = app.calendar_calls();
    let updated = calls.update(id, &body, &exists, now, &app.time_zone);
    drop(store);
    match updated {
        Ok(call) => {
            let answer = json_answer(200, json!({ "call": call }));
            if let Err(error) = calls.tick(now_ms() as f64, &app.time_zone) {
                eprintln!("calendar calls: a scheduler pass failed {error}");
            }
            drop(calls);
            app.wake_calendar_calls();
            answer
        }
        Err(refusal) => refused(refusal),
    }
}

fn delete_call(app: &App, _request: Incoming<'_>, params: &[&str]) -> Answer {
    let removed = app.calendar_calls().remove(params[0]);
    match removed {
        Ok(true) => {
            app.wake_calendar_calls();
            json_answer(200, json!({ "ok": true }))
        }
        Ok(false) => refuse(404, NO_SUCH_CALL),
        Err(error) => super::failed(error),
    }
}
