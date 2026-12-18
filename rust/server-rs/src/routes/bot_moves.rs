//! `/api/bot-moves/{bot}` (`server/routes/bot-moves.ts`, F35): a server holding one of its bots
//! while it moves into a team. Only My Cloud and the desktop app's own server hold moves
//! (`CLOUD_PERSONAL || DESKTOP_MANAGED`); a place this port owns is neither, so every method is
//! `404 Bots move into a team from My Cloud.`, as the original answers it without a move store.
//!
//! An id longer than 128 characters is no route of this file: no other route takes `/api/bot-moves/*`,
//! so the original falls through to `404 no route: METHOD PATH`.

use crate::turn::App;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, refuse};

pub(super) const ROUTES: &[RouteSpec] = &[RouteSpec {
    label: "ANY /api/bot-moves/{bot}",
    method: None,
    pattern: RoutePattern::Exact(&[Seg::Lit("bot-moves"), Seg::Id]),
    paired_allowed: true,
    handler: RouteHandler::Sync(no_moves),
}];

fn no_moves(_app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    // `/^\/api\/bot-moves\/([\w-]{1,128})$/u`.
    if params[0].len() > 128 {
        return refuse(
            404,
            &format!("no route: {} {}", request.method, request.path),
        );
    }
    refuse(404, "Bots move into a team from My Cloud.")
}
