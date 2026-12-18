//! `/api/shared-computers` and `/api/shared-computers/*` (`server/routes/shared-computers.ts`,
//! F35): a desktop lending its computer to this server.
//!
//! On a place this port owns the family is on only for the one owner's admin session, and only
//! while `features.sharedComputers` is not `false` (`ownerLends() && ownHome.owner(auth)`); for any
//! other request every path of it is the original's fall-through `404 no route`. For that session:
//!
//! - `GET /api/shared-computers`: its lent computers, none here (`{ computers: [], known: [] }`)
//! - `POST /api/shared-computers/connect`: a registration, checked as the original checks it
//! - `POST /api/shared-computers/asks`: `404 not found` (only on a person's own Cloud)
//! - `POST /api/shared-computers/{id}/{poll,lease,result,disconnect}`: no computer is lent by this
//!   session, so each is refused as the original refuses one it does not know
//! - any other path of the family `404 not found`, any other method `404 no route`
//!
//! The answers carry no `cache-control`. Not ported (`501`, see [`crate::shared_computers`]): a
//! registration the original would take, which lends the computer. A `lease` or `result` body
//! whose `jobId` is a list nested deeper than eight levels is not read here as `String(jobId)`
//! reads it (`501`).

use serde_json::{Value, json};

use crate::shared_computers::{
    NOT_AUTHORIZED, json_content_type, registration_valid, secret_valid,
};
use crate::turn::App;

use super::bot_link::read_json_kept;
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, failed, is_id, json_answer, refuse};

/// `readBody(req, 4_000_000)`: the front door keeps this much of a body for these routes.
pub(super) const BODY_LIMIT_BYTES: usize = 4_000_000;

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "ANY /api/shared-computers",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("shared-computers")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(shared_computers),
    },
    RouteSpec {
        label: "ANY /api/shared-computers/*",
        method: None,
        pattern: RoutePattern::Prefix("/api/shared-computers/"),
        paired_allowed: true,
        handler: RouteHandler::Sync(shared_computers),
    },
];

/// The original's last answer: no route took the request.
fn no_route(request: &Incoming<'_>) -> Answer {
    refuse(
        404,
        &format!("no route: {} {}", request.method, request.path),
    )
}

/// Whether `String(value)` throws (`Cannot convert object to primitive value`): an object with a
/// `toString` of its own (never a function in JSON), or a list holding one at any depth.
fn to_string_throws(value: &Value) -> bool {
    match value {
        Value::Object(object) => object.contains_key("toString"),
        Value::Array(items) => items.iter().any(to_string_throws),
        _ => false,
    }
}

fn shared_computers(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    // `enabled(auth)`: `lendingEnabled()` is false on every place this port owns, so it is
    // `ownerLends() && ownHome.owner(auth)`.
    let enabled = app.owner_lending_enabled && request.is_paired_session && request.is_admin;
    if !enabled {
        return no_route(&request);
    }
    let path = request.path;
    if request.method == "GET" && path == "/api/shared-computers" {
        // `computers.status(principal)` and `computers.known(principal)`: nothing is lent here.
        return json_answer(200, json!({ "computers": [], "known": [] }));
    }
    // A device link (`/{id}/link`) is taken only on a Cloud home.
    if request.method != "POST" || path == "/api/shared-computers" {
        return no_route(&request);
    }
    if !json_content_type(request.content_type.as_deref().unwrap_or("")) {
        return refuse(415, "JSON required");
    }
    let (body, _, cut) = match read_json_kept(&request, BODY_LIMIT_BYTES) {
        Ok(read) => read,
        Err(answer) => return answer,
    };
    if request.session_live.as_ref().is_some_and(|live| !live()) {
        return refuse(401, "Session ended");
    }
    let secret = request.computer_secret.as_deref().unwrap_or("");
    if path == "/api/shared-computers/connect" {
        if !registration_valid(&body) {
            return refuse(400, "Invalid computer registration");
        }
        let environment = match auth_rs::load_environment_id(app.data_dir()) {
            Ok(id) => id,
            Err(error) => return failed(error),
        };
        if body.get("environmentId").and_then(Value::as_str) != Some(environment.as_str()) {
            return refuse(
                409,
                "Workspace identity changed. Pair again before sharing this computer.",
            );
        }
        if !secret_valid(secret) {
            return refuse(400, "Invalid computer credential");
        }
        return Answer::NotPorted(
            "lending this computer to the server (POST /api/shared-computers/connect): shared computer lending is not ported".to_owned(),
        );
    }
    if path == "/api/shared-computers/asks" {
        return refuse(404, "not found");
    }
    let action = path
        .strip_prefix("/api/shared-computers/")
        .and_then(|rest| rest.split_once('/'))
        .filter(|(id, action)| {
            is_id(id) && matches!(*action, "poll" | "lease" | "result" | "disconnect")
        })
        .map(|(_, action)| action);
    let Some(action) = action else {
        return refuse(404, "not found");
    };
    if matches!(action, "lease" | "result") {
        // `String(body?.jobId)` is read before the computer is looked for.
        let job = body.as_object().and_then(|object| object.get("jobId"));
        if job.is_some_and(Value::is_array) && cut {
            return Answer::NotPorted(
                "a jobId nested deeper than this port reads a body".to_owned(),
            );
        }
        if job.is_some_and(to_string_throws) {
            return refuse(500, "Cannot convert object to primitive value");
        }
    }
    refuse(403, NOT_AUTHORIZED)
}
