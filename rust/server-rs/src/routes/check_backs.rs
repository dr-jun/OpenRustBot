//! The Cancel on a check-back's line (`createCheckBackRoutes`, `server/routes/check-backs.ts:99-113`,
//! F26 / K169): `POST /api/check-backs/{id}/cancel`, and `405` for any other method.
//!
//! Only a person's press reaches it. A loopback owner's press is never refused
//! (`cardAnswerRefusal(..., "deny")`); a paired session is not let in (A4b).

use serde_json::json;

use crate::check_backs::Cancel;
use crate::js::get_str;
use crate::turn::App;
use crate::visibility::VisibleSet;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, failed, json_answer, refuse};

const CANCEL: &[Seg] = &[Seg::Lit("check-backs"), Seg::Id, Seg::Lit("cancel")];

macro_rules! spec {
    ($label:expr, $method:expr, $handler:expr) => {
        RouteSpec {
            label: $label,
            method: Some($method),
            pattern: RoutePattern::Exact(CANCEL),
            paired_allowed: false,
            handler: RouteHandler::Sync($handler),
        }
    };
}

pub(super) const ROUTES: &[RouteSpec] = &[
    spec!(
        "POST /api/check-backs/{id}/cancel",
        "POST",
        |app, req, p| app.cancel_check_back(&req, p[0])
    ),
    spec!("GET /api/check-backs/{id}/cancel", "GET", |_, _, _| {
        not_allowed()
    }),
    spec!("PUT /api/check-backs/{id}/cancel", "PUT", |_, _, _| {
        not_allowed()
    }),
    spec!("PATCH /api/check-backs/{id}/cancel", "PATCH", |_, _, _| {
        not_allowed()
    }),
    spec!(
        "DELETE /api/check-backs/{id}/cancel",
        "DELETE",
        |_, _, _| not_allowed()
    ),
];

fn not_allowed() -> Answer {
    refuse(405, "method not allowed")
}

const GONE: &str = "That check-back already ran or was cancelled.";

impl App {
    fn cancel_check_back(&self, request: &Incoming<'_>, id: &str) -> Answer {
        let mut store = self.store();
        let mut checks = self.check_backs();
        let Some(record) = checks.get(id).cloned() else {
            return refuse(404, GONE);
        };
        if checks.timer_acts(crate::js::now_ms()) {
            return Answer::NotPorted(
                "a check-back while one is due or was starting (the check-back timer)".to_owned(),
            );
        }
        let seen = VisibleSet::new(&store.bots, request.viewer.clone());
        if !seen.thread(get_str(&record, "threadId").unwrap_or(""), &store.bots) {
            return refuse(404, GONE);
        }
        match checks.cancel(id, &mut store) {
            Ok(Cancel::Cancelled) => json_answer(200, json!({ "ok": true })),
            Ok(Cancel::Started) => refuse(409, "That check-back already started."),
            Err(error) => failed(error),
        }
    }
}
