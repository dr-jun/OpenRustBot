//! Move-freeze routes and write-refusal gate (`server/routes/move-freeze.ts`, feature F47 / K215):
//!
//! - `GET /api/move/freeze`
//! - `POST /api/move/freeze` (4 KiB body cap)
//! - `DELETE /api/move/freeze` (4 KiB body cap)
//! - `POST /api/move/forget`
//! - Wrong methods on `/api/move/freeze` and `/api/move/forget` (`405 {"error":"method not allowed"}`)
//! - Companion phone `410 home_moved` refusal and frozen-server `409 moved` write-refusal gate.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::js::{Obj, now_ms, trim, utf16_len};
use crate::move_freeze::phone_moved_refusal;
use crate::turn::App;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, failed, json_answer, read_body_limited, refuse};

/// `readBody(req, 4096)` (`server/routes/move-freeze.ts:50, 60`).
pub const MOVE_FREEZE_BODY_LIMIT_BYTES: usize = 4_096;

/// Node's `process.platform` string on this target (`server/routes/move-freeze.ts:26`).
pub const NODE_PLATFORM: &str = if cfg!(target_os = "macos") {
    "darwin"
} else if cfg!(target_os = "windows") {
    "win32"
} else {
    "linux"
};

const LOOPBACK_ONLY_ERROR: &str = "Only OpenMausBot on this computer can do this.";
const FREEZE_BODY_ERROR: &str = "send { cloud, place? }: the home's address, and its name when it is a server of the person's own";
const THAW_BODY_ERROR: &str =
    r#"send {}, or { automations: "off" } to lift it with every automation off"#;
const FORGET_NOT_FROZEN_ERROR: &str =
    "Only a computer whose bots moved to My Cloud deletes its copy.";

/// Automation store filenames managed by the original server (`server/move-freeze.ts`).
const AUTOMATION_FILES: [&str; 5] = [
    "routines.json",
    "calendar-calls.json",
    "webhooks.json",
    "app-triggers.json",
    "waits.json",
];

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/move/freeze",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("move"), Seg::Lit("freeze")]),
        paired_allowed: true,
        handler: RouteHandler::Async(|app, req, _| {
            Box::pin(async move { app.handle_move_freeze_route(req) })
        }),
    },
    RouteSpec {
        label: "POST /api/move/freeze",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("move"), Seg::Lit("freeze")]),
        paired_allowed: true,
        handler: RouteHandler::Async(|app, req, _| {
            Box::pin(async move { app.handle_move_freeze_route(req) })
        }),
    },
    RouteSpec {
        label: "DELETE /api/move/freeze",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("move"), Seg::Lit("freeze")]),
        paired_allowed: true,
        handler: RouteHandler::Async(|app, req, _| {
            Box::pin(async move { app.handle_move_freeze_route(req) })
        }),
    },
    RouteSpec {
        label: "ANY /api/move/freeze",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("move"), Seg::Lit("freeze")]),
        paired_allowed: true,
        handler: RouteHandler::Async(|app, req, _| {
            Box::pin(async move { app.handle_move_freeze_route(req) })
        }),
    },
    RouteSpec {
        label: "POST /api/move/forget",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("move"), Seg::Lit("forget")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_move_forget_route(req)),
    },
    RouteSpec {
        label: "ANY /api/move/forget",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("move"), Seg::Lit("forget")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_move_forget_route(req)),
    },
];

/// Parses `freezeBody`: `z.object({ cloud: z.string().url().max(300).optional(), place: z.string().trim().min(1).max(120).optional() })`.
fn parse_freeze_body(value: &Value) -> Option<(Option<String>, Option<String>)> {
    let map = value.as_object()?;
    let cloud = match map.get("cloud") {
        None => None,
        Some(Value::String(raw)) => {
            if utf16_len(raw) > 300 || raw.trim() != raw || url::Url::parse(raw).is_err() {
                return None;
            }
            Some(raw.clone())
        }
        Some(_) => return None,
    };
    let place = match map.get("place") {
        None => None,
        Some(Value::String(raw)) => {
            let trimmed = trim(raw);
            let len = utf16_len(trimmed);
            if len == 0 || len > 120 {
                return None;
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return None,
    };
    Some((cloud, place))
}

/// Parses `thawBody`: `z.object({ automations: z.literal("off").optional() })`.
fn parse_thaw_body(value: &Value) -> Option<bool> {
    let map = value.as_object()?;
    match map.get("automations") {
        None => Some(false),
        Some(Value::String(s)) if s == "off" => Some(true),
        Some(_) => None,
    }
}

/// Returns true if any automation file exists on disk with potentially active items that Rust does
/// not yet manage. On a place without those files (or with only empty lists), switching automations
/// off is a no-op.
fn has_unported_automation_state(data_dir: &std::path::Path) -> bool {
    for name in AUTOMATION_FILES {
        let path = data_dir.join(name);
        if !path.exists() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            return true;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return true;
        };
        let empty = match &value {
            Value::Array(items) => items.is_empty(),
            Value::Object(map) => {
                // Known store wrappers hold an array under routines/calls/webhooks/triggers/waits.
                let mut found_array = false;
                let mut all_empty = true;
                for key in ["routines", "calls", "webhooks", "triggers", "waits"] {
                    if let Some(Value::Array(items)) = map.get(key) {
                        found_array = true;
                        if !items.is_empty() {
                            all_empty = false;
                        }
                    }
                }
                found_array && all_empty
            }
            _ => false,
        };
        if !empty {
            return true;
        }
    }
    false
}

/// Builds the `410 home_moved` payload for a companion phone hitting a frozen server
/// (`server/routes/move-freeze.ts:30-33`).
pub fn companion_moved_payload(place: Option<&str>) -> Value {
    let mut out = Obj::new();
    out.insert(
        "error".into(),
        Value::String(phone_moved_refusal(place, NODE_PLATFORM)),
    );
    out.insert("code".into(), json!("home_moved"));
    if let Some(place) = place.filter(|p| !p.is_empty()) {
        out.insert("place".into(), Value::String(place.to_owned()));
    }
    Value::Object(out)
}

impl App {
    /// Enforces `createMoveFreezeRoutes`'s front-of-table checks (`server/routes/move-freeze.ts:30-33, 71-72`):
    ///
    /// 1. Companion phone `410 home_moved` when frozen and liftable (except `GET /api/health`).
    /// 2. Frozen-server `409 moved` write refusal on every path other than `/api/move/freeze` and
    ///    `/api/move/forget` (which are handled by their own route entries).
    pub(super) fn check_move_freeze_gate(&self, request: &Incoming<'_>) -> Option<Answer> {
        let (frozen, lifts, place) = {
            let freeze = self.move_freeze();
            (
                freeze.frozen(),
                freeze.lifts(),
                freeze.place().map(str::to_owned),
            )
        };
        if !frozen {
            return None;
        }
        if !request.is_paired_session
            && request.companion_device.is_some()
            && lifts
            && !(request.method == "GET" && request.path == "/api/health")
        {
            return Some(json_answer(410, companion_moved_payload(place.as_deref())));
        }
        if request.path == "/api/move/freeze" || request.path == "/api/move/forget" {
            return None;
        }
        let refused = self.move_freeze().refuses(request.method, request.path)?;
        Some(json_answer(
            409,
            json!({ "error": refused, "code": "moved" }),
        ))
    }

    fn handle_move_forget_route(&self, request: Incoming<'_>) -> Answer {
        if request.is_paired_session {
            return refuse(403, LOOPBACK_ONLY_ERROR);
        }
        if request.method != "POST" {
            return refuse(405, "method not allowed");
        }
        let forgot = match self.move_freeze().forget() {
            Ok(forgot) => forgot,
            Err(error) => return failed(error.to_string()),
        };
        if !forgot {
            return refuse(409, FORGET_NOT_FROZEN_ERROR);
        }
        self.trigger_restart();
        json_answer(200, json!({ "forgot": true }))
    }

    fn handle_move_freeze_route(self: &Arc<Self>, request: Incoming<'_>) -> Answer {
        if request.is_paired_session {
            return refuse(403, LOOPBACK_ONLY_ERROR);
        }
        match request.method {
            "GET" => {
                let who = self.move_wait();
                let freeze = self.move_freeze();
                let frozen = freeze.frozen();
                let mut out = Obj::new();
                out.insert("frozen".into(), Value::Bool(frozen));
                if frozen && let Some(cloud) = freeze.cloud().filter(|c| !c.is_empty()) {
                    out.insert("cloud".into(), Value::String(cloud.to_owned()));
                }
                if frozen && let Some(place) = freeze.place().filter(|p| !p.is_empty()) {
                    out.insert("place".into(), Value::String(place.to_owned()));
                }
                if let Some(wait) = who {
                    out.insert("busy".into(), Value::String(wait.name));
                    out.insert("what".into(), Value::String(wait.what.to_owned()));
                }
                json_answer(200, Value::Object(out))
            }
            "POST" => {
                let body =
                    match read_body_limited(request.body_slice(), MOVE_FREEZE_BODY_LIMIT_BYTES) {
                        Ok(body) => body,
                        Err(answer) => return answer,
                    };
                let Some((cloud, place)) = parse_freeze_body(&body) else {
                    return refuse(400, FREEZE_BODY_ERROR);
                };
                if !self.is_move_frozen() {
                    if let Some(who) = self.move_wait() {
                        return json_answer(
                            409,
                            json!({
                                "error": "A bot is still working.",
                                "busy": who.name,
                                "what": who.what,
                            }),
                        );
                    }
                    let freeze_result =
                        self.move_freeze()
                            .freeze(cloud.as_deref(), place.as_deref(), now_ms());
                    if let Err(error) = freeze_result {
                        return failed(error);
                    }
                    self.stop_memory_upkeep();
                }
                json_answer(200, json!({ "frozen": true }))
            }
            "DELETE" => {
                let body =
                    match read_body_limited(request.body_slice(), MOVE_FREEZE_BODY_LIMIT_BYTES) {
                        Ok(body) => body,
                        Err(answer) => return answer,
                    };
                let Some(turn_off_automations) = parse_thaw_body(&body) else {
                    return refuse(400, THAW_BODY_ERROR);
                };
                {
                    let freeze = self.move_freeze();
                    if !freeze.lifts() {
                        return json_answer(409, json!({ "error": freeze.refusal() }));
                    }
                }
                if turn_off_automations && has_unported_automation_state(self.data_dir()) {
                    return Answer::NotPorted(
                        "switching active automations off during DELETE /api/move/freeze"
                            .to_owned(),
                    );
                }
                let (was_frozen, unfrozen) = {
                    let mut freeze = self.move_freeze();
                    let was_frozen = freeze.frozen();
                    let outcome = match freeze.unfreeze() {
                        Ok(true) => Ok(true),
                        Ok(false) => Ok(false),
                        Err(error) => Err(error.to_string()),
                    };
                    (was_frozen, outcome)
                };
                match unfrozen {
                    Ok(true) => {
                        if was_frozen && tokio::runtime::Handle::try_current().is_ok() {
                            self.start_memory_upkeep();
                        }
                        json_answer(200, json!({ "frozen": false }))
                    }
                    Ok(false) => {
                        let refusal = self.move_freeze().refusal();
                        json_answer(409, json!({ "error": refusal }))
                    }
                    Err(error) => failed(error),
                }
            }
            _ => refuse(405, "method not allowed"),
        }
    }
}
