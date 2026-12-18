//! Live call routes (`server/routes/live.ts`, feature F28):
//!
//! - `POST /api/live/session`: a call started
//! - `POST /api/live/call/end`: a call ended
//! - `GET /api/live/call`: the running call
//! - `POST /api/live/relay`: a relayed call's events
//! - `POST /api/live/device-revoked`: the companion says a phone was unpaired
//! - `PATCH /api/live/settings`: Live call settings saved
//! - Any other method on these paths: the original's fall-through `404 no route`.
//!
//! No call runs here: one that would start is refused as not ported (see [`crate::live`]).

use serde_json::{Value, json};

use crate::live::{
    end_valid, has_call_key, limited_provider, live_settings_for, live_setup_problem, needs_key,
    parse_session, parse_settings, relay_valid, save_live_settings,
};
use crate::turn::App;

use super::calendar_calls::no_route;
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer, read_body, refuse};

const NOT_RUNNING: &str = "That call is not running.";

macro_rules! route_method {
    () => {
        None
    };
    ($method:literal) => {
        Some($method)
    };
}

macro_rules! live_routes {
    ($(($($method:literal)?) $label:literal [$($seg:expr),*] => $handler:expr;)*) => {
        &[$(RouteSpec {
            label: $label,
            method: route_method!($($method)?),
            pattern: RoutePattern::Exact(&[$($seg),*]),
            paired_allowed: false,
            handler: RouteHandler::Sync($handler),
        },)*]
    };
}

pub(super) const ROUTES: &[RouteSpec] = live_routes! {
    ("POST") "POST /api/live/session" [Seg::Lit("live"), Seg::Lit("session")] => start_call;
    () "ANY /api/live/session" [Seg::Lit("live"), Seg::Lit("session")] => no_route;
    ("POST") "POST /api/live/call/end" [Seg::Lit("live"), Seg::Lit("call"), Seg::Lit("end")] => end_call;
    () "ANY /api/live/call/end" [Seg::Lit("live"), Seg::Lit("call"), Seg::Lit("end")] => no_route;
    ("GET") "GET /api/live/call" [Seg::Lit("live"), Seg::Lit("call")] => current_call;
    () "ANY /api/live/call" [Seg::Lit("live"), Seg::Lit("call")] => no_route;
    ("POST") "POST /api/live/relay" [Seg::Lit("live"), Seg::Lit("relay")] => relay;
    () "ANY /api/live/relay" [Seg::Lit("live"), Seg::Lit("relay")] => no_route;
    ("POST") "POST /api/live/device-revoked" [Seg::Lit("live"), Seg::Lit("device-revoked")] => device_revoked;
    () "ANY /api/live/device-revoked" [Seg::Lit("live"), Seg::Lit("device-revoked")] => no_route;
    ("PATCH") "PATCH /api/live/settings" [Seg::Lit("live"), Seg::Lit("settings")] => save_settings;
    () "ANY /api/live/settings" [Seg::Lit("live"), Seg::Lit("settings")] => no_route;
};

/// `bodyOf(req, readBody)`: a body that cannot be read is no body.
fn body_of(request: &Incoming<'_>) -> Result<Option<Value>, Answer> {
    match read_body(request.body_slice()) {
        Ok(body) => Ok(Some(body)),
        Err(Answer::NotPorted(what)) => Err(Answer::NotPorted(what)),
        Err(_) => Ok(None),
    }
}

fn start_call(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match body_of(&request) {
        Ok(body) => body,
        Err(answer) => return answer,
    };
    let Some(asked) = parse_session(body.as_ref()) else {
        return refuse(400, "The call request was not valid.");
    };
    // `resolveTarget`: the bot, and a chat of its own.
    let store = app.store();
    let Some(bot) = store.bot(&asked.bot_id) else {
        return refuse(404, "That bot or chat does not exist.");
    };
    let bot_id = bot
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let target = asked.thread_id.clone().unwrap_or_else(|| {
        bot.get("threadId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    });
    let owner = store
        .bot_by_thread(&target)
        .and_then(|owner| owner.get("id").and_then(Value::as_str))
        .map(str::to_owned);
    drop(store);
    if owner.as_deref() != Some(bot_id.as_str()) {
        return refuse(404, "That bot or chat does not exist.");
    }
    let place = app.voice();
    let cfg = match place.load() {
        Ok(cfg) => cfg,
        Err(what) => return Answer::NotPorted(what),
    };
    if let Some(provider) = limited_provider(&cfg) {
        return Answer::NotPorted(format!(
            "a Live call through the {provider} provider, which only an admin or the owner may start"
        ));
    }
    if asked.sdp.is_none() {
        return refuse(400, "The call request was not valid.");
    }
    let device = request
        .companion
        .then_some(request.companion_device_header.as_deref())
        .flatten();
    if device.is_some_and(|device| place.device_revoked(device)) {
        return refuse(401, "The sign-in that started this call has ended.");
    }
    let problem = live_setup_problem(&place, &cfg);
    if problem.is_some() || !has_call_key(&place, &cfg) {
        return json_answer(409, needs_key(problem));
    }
    Answer::NotPorted("starting a Live call, which asks OpenAI for a session".to_owned())
}

fn end_call(_app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match body_of(&request) {
        Ok(body) => body,
        Err(answer) => return answer,
    };
    if !end_valid(body.as_ref()) {
        return refuse(400, "The request was not valid.");
    }
    refuse(404, NOT_RUNNING)
}

fn current_call(_app: &App, _request: Incoming<'_>, _params: &[&str]) -> Answer {
    json_answer(200, json!({ "call": null }))
}

fn relay(_app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match body_of(&request) {
        Ok(body) => body,
        Err(answer) => return answer,
    };
    if !relay_valid(body.as_ref()) {
        return refuse(400, "The call update was not valid.");
    }
    refuse(404, NOT_RUNNING)
}

/// Whether a phone-push or phone-activity file names this phone (`phonePush.forget`,
/// `phoneActivity.forget` would change it and tell the relay).
fn phone_registered(app: &App, device: &str) -> Result<bool, String> {
    let key = format!("\"companion:{device}\"");
    for name in ["push-devices.json", "push-activity.json"] {
        match std::fs::read(app.data_dir().join(name)) {
            Ok(bytes) => {
                if String::from_utf8_lossy(&bytes).contains(&key) {
                    return Ok(true);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{name} could not be read: {error}")),
        }
    }
    Ok(false)
}

fn device_revoked(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    if !request.companion {
        return refuse(
            403,
            "Only the phone companion can report an unpaired phone.",
        );
    }
    let Some(device) = request.companion_device_header.as_deref() else {
        return refuse(400, "The unpaired phone was not named.");
    };
    match phone_registered(app, device) {
        Ok(false) => {}
        Ok(true) => {
            return Answer::NotPorted(
                "forgetting an unpaired phone's push registration, which tells the push relay"
                    .to_owned(),
            );
        }
        Err(what) => return Answer::NotPorted(what),
    }
    app.voice().revoke_device(device);
    json_answer(200, json!({ "call": null }))
}

fn save_settings(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match body_of(&request) {
        Ok(body) => body,
        Err(answer) => return answer,
    };
    let patch = match parse_settings(body.as_ref()) {
        Ok(patch) => patch,
        Err(error) => return refuse(400, error),
    };
    if patch.is_empty() {
        return refuse(400, "nothing to save");
    }
    let mut place = app.voice();
    let current = match place.load() {
        Ok(cfg) => cfg.live,
        Err(what) => return Answer::NotPorted(what),
    };
    if let Err(what) = save_live_settings(&mut place, &current, patch) {
        return Answer::NotPorted(what);
    }
    match place.load() {
        Ok(cfg) => {
            place.saved_provider = Some(
                cfg.live
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            );
            json_answer(200, json!({ "live": live_settings_for(&place, &cfg) }))
        }
        Err(what) => Answer::NotPorted(what),
    }
}
