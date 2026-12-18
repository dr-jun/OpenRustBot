//! `/api/places/elsewhere` (`server/routes/places-elsewhere.ts`, F35): the person's app tells this
//! place the names of the bots in their other places (`PUT`, replacing what it said before) and
//! reads back what it said (`GET`). Only this place's owner: a loopback request, or the one
//! owner's admin session on a server nobody else signs in to. Every answer says
//! `cache-control: no-store`; another method is `405`.
//!
//! Not ported (`501`): a body to save, or a kept file, with half of a surrogate pair in it (see
//! [`crate::places_elsewhere`]).

use serde_json::json;

use crate::js::now_ms;
use crate::places_elsewhere::{Kept, parse_input};
use crate::turn::App;

use super::bot_link::{no_store, read_json};
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, failed, json_answer, refuse};

pub(super) const ROUTES: &[RouteSpec] = &[RouteSpec {
    label: "ANY /api/places/elsewhere",
    method: None,
    pattern: RoutePattern::Exact(&[Seg::Lit("places"), Seg::Lit("elsewhere")]),
    paired_allowed: true,
    handler: RouteHandler::Sync(elsewhere),
}];

/// `readBody(req, 256 * 1024)`.
const BODY_BYTES: usize = 256 * 1024;

fn elsewhere(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    no_store(app.places_elsewhere_route(&request))
}

impl App {
    fn places_elsewhere_route(&self, request: &Incoming<'_>) -> Answer {
        // `owner(auth)`: any loopback request, or the one owner's admin session.
        if request.is_paired_session && !request.is_admin {
            return refuse(
                403,
                "Only this place's owner can say where their other bots live.",
            );
        }
        match request.method {
            "GET" => {
                return match self.places_elsewhere().read() {
                    Kept::None => json_answer(200, json!({ "v": 1, "places": [] })),
                    Kept::Said(said) => json_answer(200, said.to_json()),
                    Kept::Unheld(_) => Answer::NotPorted(
                        "a places-elsewhere.json with half of a surrogate pair in it".to_owned(),
                    ),
                };
            }
            "PUT" => {}
            _ => return refuse(405, "method not allowed"),
        }
        let (body, unheld) = match read_json(request, BODY_BYTES) {
            Ok(read) => read,
            Err(answer) => return answer,
        };
        let Some(said) = parse_input(&body) else {
            return refuse(
                400,
                "send { v: 1, self: { name, kind }, places: [{ name, kind, bots }] }",
            );
        };
        if unheld {
            return Answer::NotPorted(
                "saving where the person's other bots live with half of a surrogate pair in a name"
                    .to_owned(),
            );
        }
        match self.places_elsewhere().write(&said, now_ms() as f64) {
            Ok(()) => json_answer(200, json!({ "ok": true })),
            Err(error) => failed(error),
        }
    }
}
