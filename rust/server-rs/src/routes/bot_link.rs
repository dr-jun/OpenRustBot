//! The link between a person's computer and their Cloud (`server/routes/bot-link.ts`, F35), off:
//!
//! - `/api/bot-link`: the app on this computer reads the switch (`GET`) and sets it (`PUT`)
//! - `/api/bot-link/bots`: the app on this computer lists its other places' bots (`GET`)
//! - `/api/bot-link/pair`: the owner pairs a computer (`POST`) or unpairs one (`DELETE`)
//! - `/api/bot-link/sync`, `/api/bot-link/file`: only a link's own sign-in, while the link is on
//!
//! Every method of these paths is the route's own (`405 method not allowed` where it takes none),
//! and each answer says `cache-control: no-store`, refusals included. "The app on this computer" is
//! a loopback request this place trusts as its owner; "the owner" is the one owner's admin session
//! (`ownHome.owner`, a server no one else signs in to).
//!
//! Not ported (`501`, see [`crate::bot_link`]): turning the link on, telling a Cloud whose link
//! ended untold that it is awake, and pairing a computer.

use serde_json::{Value, json};

use crate::bot_link::{
    Reach, Switch, off_status, origin_reach, pair_valid, parse_switch, read_ended,
};
use crate::js::now_ms;
use crate::js_text::{JSON_KEPT_DEPTH, json_parse_kept};
use crate::places_elsewhere::lone_surrogate_escape;
use crate::turn::App;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer, refuse};

macro_rules! any_method {
    ($label:literal, [$($seg:expr),*], $handler:expr) => {
        RouteSpec {
            label: $label,
            method: None,
            pattern: RoutePattern::Exact(&[$($seg),*]),
            paired_allowed: true,
            handler: RouteHandler::Sync($handler),
        }
    };
}

pub(super) const ROUTES: &[RouteSpec] = &[
    any_method!("ANY /api/bot-link", [Seg::Lit("bot-link")], switch),
    any_method!(
        "ANY /api/bot-link/bots",
        [Seg::Lit("bot-link"), Seg::Lit("bots")],
        other_bots
    ),
    any_method!(
        "ANY /api/bot-link/pair",
        [Seg::Lit("bot-link"), Seg::Lit("pair")],
        pair
    ),
    any_method!(
        "ANY /api/bot-link/sync",
        [Seg::Lit("bot-link"), Seg::Lit("sync")],
        link_only
    ),
    any_method!(
        "ANY /api/bot-link/file",
        [Seg::Lit("bot-link"), Seg::Lit("file")],
        link_only
    ),
];

/// `readBody(req, 16 * 1024)` of the switch and the pairing.
const SMALL_BODY_BYTES: usize = 16 * 1024;

const SWITCH_SHAPE: &str = "send { on: true, origin, token, name, cloud: { id, name } }, { on: false } or { cloud: \"asleep\" | \"awake\", origin }";

/// An answer sent after `res.setHeader("cache-control", "no-store")`.
pub(super) fn no_store(answer: Answer) -> Answer {
    match answer {
        Answer::Json(status, body) => Answer::Bytes {
            status,
            headers: vec![
                ("cache-control".to_owned(), "no-store".to_owned()),
                ("content-type".to_owned(), "application/json".to_owned()),
            ],
            body: body.into_bytes(),
        },
        other => other,
    }
}

/// `readBody(req, limit)` (`server/harness/http.ts:38-81`) as these routes take it: `413 body too
/// large` past `limit`, `{}` for nothing, `400 invalid JSON body` for what `JSON.parse` refuses.
/// Beside the value: whether it holds half of a surrogate pair (read as U+FFFD), and whether
/// something deeper than [`crate::js_text::JSON_KEPT_DEPTH`] levels was read and kept as `null`.
pub(super) fn read_json_kept(
    request: &Incoming<'_>,
    limit: usize,
) -> Result<(Value, bool, bool), Answer> {
    let body = request.body_slice();
    if body.exceeds(limit) {
        return Err(refuse(413, "body too large"));
    }
    let text = String::from_utf8_lossy(body.bytes);
    if text.is_empty() {
        return Ok((json!({}), false, false));
    }
    match json_parse_kept(&text, JSON_KEPT_DEPTH) {
        Some((value, cut)) => Ok((value, lone_surrogate_escape(&text), cut)),
        None => Err(refuse(400, "invalid JSON body")),
    }
}

/// [`read_json_kept`] without the depth: the schemas of these routes never read that deep.
pub(super) fn read_json(request: &Incoming<'_>, limit: usize) -> Result<(Value, bool), Answer> {
    read_json_kept(request, limit).map(|(value, unheld, _)| (value, unheld))
}

/// `deps.local(auth)`: the app on this computer (a loopback request not on a shared server's
/// service trust).
fn local(request: &Incoming<'_>) -> bool {
    !request.is_paired_session && request.is_admin
}

/// `deps.owner(auth)`: on a server only its one owner signs in to, that owner's admin session.
fn owner(request: &Incoming<'_>) -> bool {
    request.is_paired_session && request.is_admin
}

/// `/api/bot-link/bots`.
fn other_bots(_app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    no_store(if !local(&request) {
        refuse(
            403,
            "Only the app on this computer lists its other places' bots.",
        )
    } else if request.method != "GET" {
        refuse(405, "method not allowed")
    } else {
        json_answer(200, json!({ "bots": [] }))
    })
}

/// `/api/bot-link`.
fn switch(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    no_store(app.link_switch(&request))
}

/// `/api/bot-link/pair`.
fn pair(_app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    no_store(if !owner(&request) {
        refuse(
            403,
            "Only this place's owner can link their computer to it.",
        )
    } else {
        match request.method {
            // No computer's link is taken here, so there is none to end.
            "DELETE" => json_answer(200, json!({ "ok": true })),
            "POST" => match read_json(&request, SMALL_BODY_BYTES) {
                Err(answer) => answer,
                Ok((body, _)) if !pair_valid(&body) => {
                    refuse(400, "send { computer: { id, name }, name }")
                }
                Ok(_) => Answer::NotPorted(
                    "pairing a computer with this place (POST /api/bot-link/pair): the link's own sign-in and the computer's link are not ported".to_owned(),
                ),
            },
            _ => refuse(405, "method not allowed"),
        }
    })
}

/// `/api/bot-link/sync` and `/api/bot-link/file`: no session is a link's while the link is off.
fn link_only(_app: &App, _request: Incoming<'_>, _params: &[&str]) -> Answer {
    no_store(refuse(
        403,
        "This link is off. Turn it on again in the app.",
    ))
}

impl App {
    /// `/api/bot-link` (`STATE_PATH`) of a link that is off.
    fn link_switch(&self, request: &Incoming<'_>) -> Answer {
        if !local(request) {
            return refuse(
                403,
                "Only the app on this computer can turn the link to the Cloud on or off.",
            );
        }
        let status = || match read_ended(self.data_dir(), now_ms() as f64) {
            Ok(ended) => json_answer(200, off_status(&ended)),
            Err(what) => Answer::NotPorted(what),
        };
        match request.method {
            "GET" => return status(),
            "PUT" => {}
            _ => return refuse(405, "method not allowed"),
        }
        let (body, unheld) = match read_json(request, SMALL_BODY_BYTES) {
            Ok(read) => read,
            Err(answer) => return answer,
        };
        match parse_switch(&body) {
            None => refuse(400, SWITCH_SHAPE),
            Some(Switch::Off) => status(),
            Some(Switch::Cloud { awake, origin }) => {
                // `dialer.tellEnded(origin)`: each link to that Cloud that ended untold is told now.
                // An address with half of a surrogate pair names no Cloud the file keeps (one with
                // such a half is not read here), though it reads as U+FFFD here.
                if awake && !unheld {
                    match read_ended(self.data_dir(), now_ms() as f64) {
                        Err(what) => return Answer::NotPorted(what),
                        Ok(ended) if ended.iter().any(|one| one.origin == origin) => {
                            return Answer::NotPorted(
                                "telling a Cloud whose link ended untold that it ended (PUT /api/bot-link { cloud: \"awake\" }): a request to that Cloud".to_owned(),
                            );
                        }
                        Ok(_) => {}
                    }
                }
                status()
            }
            Some(Switch::On { origin }) => match origin_reach(&origin) {
                Reach::InvalidUrl => refuse(500, "Invalid URL"),
                Reach::Nowhere => refuse(400, "The Cloud's address must be https."),
                Reach::Dials => Answer::NotPorted(
                    "turning the link to a Cloud on (PUT /api/bot-link { on: true }): the computer would dial the Cloud".to_owned(),
                ),
                Reach::Unknown => Answer::NotPorted(format!(
                    "an address whose host this port's URL parser refuses and the original's may take ({origin})"
                )),
            },
        }
    }
}
