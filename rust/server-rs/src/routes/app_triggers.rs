//! App-event automation routes (`createAppTriggerHost(...).routes`, `server/app-trigger-host.ts:106-168`,
//! F26):
//!
//! - `GET /api/app-triggers`, `GET /api/app-triggers/events?botId=`, `POST /api/app-triggers/sync`
//! - `POST /api/app-triggers`
//! - `POST /api/app-triggers/{id}/test`, `PATCH /api/app-triggers/{id}`, `DELETE /api/app-triggers/{id}`
//!
//! Every error inside is answered `{ error }` with its status, or 400 (the route's own `catch`).
//! Any other method on these paths passes, and no later route takes it: `404 no route`. A paired
//! session is not let in (A4b).

use serde_json::{Value, json};

use crate::app_triggers::{Failure, Patch, app_label, bot_may_watch_app};
use crate::js::get_str;
use crate::turn::App;
use crate::visibility::VisibleSet;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::webhooks::no_route;
use super::{Answer, Incoming, NO_SUCH_BOT, json_answer, param, read_body, refuse};

const TRIGGERS: &[Seg] = &[Seg::Lit("app-triggers")];
const TRIGGER: &[Seg] = &[Seg::Lit("app-triggers"), Seg::Id];
const TRIGGER_SUB: &[Seg] = &[Seg::Lit("app-triggers"), Seg::Id, Seg::Id];

macro_rules! spec {
    ($label:expr, $method:expr, $pattern:expr, $handler:expr) => {
        RouteSpec {
            label: $label,
            method: Some($method),
            pattern: RoutePattern::Exact($pattern),
            paired_allowed: false,
            handler: RouteHandler::Sync($handler),
        }
    };
}

pub(super) const ROUTES: &[RouteSpec] = &[
    spec!("GET /api/app-triggers", "GET", TRIGGERS, |app, req, _| app
        .list_app_triggers(&req)),
    spec!("POST /api/app-triggers", "POST", TRIGGERS, |app, req, _| {
        app.create_app_trigger(&req)
    }),
    spec!("PUT /api/app-triggers", "PUT", TRIGGERS, |_, req, _| {
        no_route(&req)
    }),
    spec!("PATCH /api/app-triggers", "PATCH", TRIGGERS, |_, req, _| {
        no_route(&req)
    }),
    spec!(
        "DELETE /api/app-triggers",
        "DELETE",
        TRIGGERS,
        |_, req, _| no_route(&req)
    ),
    spec!(
        "GET /api/app-triggers/{id}",
        "GET",
        TRIGGER,
        |app, req, p| app.app_trigger_item(&req, p[0], None)
    ),
    spec!(
        "POST /api/app-triggers/{id}",
        "POST",
        TRIGGER,
        |app, req, p| app.app_trigger_item(&req, p[0], None)
    ),
    spec!(
        "PUT /api/app-triggers/{id}",
        "PUT",
        TRIGGER,
        |app, req, p| app.app_trigger_item(&req, p[0], None)
    ),
    spec!(
        "PATCH /api/app-triggers/{id}",
        "PATCH",
        TRIGGER,
        |app, req, p| app.app_trigger_item(&req, p[0], None)
    ),
    spec!(
        "DELETE /api/app-triggers/{id}",
        "DELETE",
        TRIGGER,
        |app, req, p| app.app_trigger_item(&req, p[0], None)
    ),
    spec!(
        "GET /api/app-triggers/{id}/{action}",
        "GET",
        TRIGGER_SUB,
        |app, req, p| app.app_trigger_item(&req, p[0], Some(p[1]))
    ),
    spec!(
        "POST /api/app-triggers/{id}/{action}",
        "POST",
        TRIGGER_SUB,
        |app, req, p| app.app_trigger_item(&req, p[0], Some(p[1]))
    ),
    spec!(
        "PUT /api/app-triggers/{id}/{action}",
        "PUT",
        TRIGGER_SUB,
        |app, req, p| app.app_trigger_item(&req, p[0], Some(p[1]))
    ),
    spec!(
        "PATCH /api/app-triggers/{id}/{action}",
        "PATCH",
        TRIGGER_SUB,
        |app, req, p| app.app_trigger_item(&req, p[0], Some(p[1]))
    ),
    spec!(
        "DELETE /api/app-triggers/{id}/{action}",
        "DELETE",
        TRIGGER_SUB,
        |app, req, p| app.app_trigger_item(&req, p[0], Some(p[1]))
    ),
];

/// The route's `catch`: the error's status, or 400.
fn failure(failed: Failure) -> Answer {
    match failed {
        Failure::Status(status, message) => refuse(status, &message),
        Failure::NotPorted(reason) => Answer::NotPorted(reason),
    }
}

impl App {
    /// `GET /api/app-triggers`: the automations of the bots this viewer sees, and only their attempts.
    fn list_app_triggers(&self, request: &Incoming<'_>) -> Answer {
        let store = self.store();
        let triggers = self.app_triggers();
        let mut snapshot = match triggers.snapshot() {
            Ok(snapshot) => snapshot,
            Err(failed) => return failure(failed),
        };
        let seen = VisibleSet::new(&store.bots, request.viewer.clone());
        let shown: Vec<Value> = triggers
            .list()
            .into_iter()
            .filter(|trigger| seen.bot_id(get_str(trigger, "botId").unwrap_or(""), &store.bots))
            .map(Value::Object)
            .collect();
        let ids: Vec<&str> = shown
            .iter()
            .filter_map(|trigger| trigger.get("id").and_then(Value::as_str))
            .collect();
        let attempts: Vec<Value> = snapshot
            .get("attempts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|attempt| {
                attempt
                    .get("triggerId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| ids.contains(&id))
            })
            .cloned()
            .collect();
        snapshot.insert("attempts".into(), Value::Array(attempts));
        snapshot.insert("triggers".into(), Value::Array(shown));
        json_answer(200, Value::Object(snapshot))
    }

    /// `GET /api/app-triggers/events?botId=`: what a bot could watch.
    fn app_trigger_events(&self, request: &Incoming<'_>) -> Answer {
        let bot_id = param(request.query, "botId").unwrap_or_default();
        if self.store().bot(&bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        match self.app_triggers().catalog() {
            Ok(catalog) => json_answer(200, catalog),
            Err(failed) => failure(failed),
        }
    }

    /// `POST /api/app-triggers/sync`: reconciled, then every automation and attempt.
    fn sync_app_triggers(&self) -> Answer {
        let triggers = self.app_triggers();
        if let Err(failed) = triggers.reconcile() {
            return failure(failed);
        }
        match triggers.snapshot() {
            Ok(snapshot) => json_answer(200, Value::Object(snapshot)),
            Err(failed) => failure(failed),
        }
    }

    /// `POST /api/app-triggers`.
    fn create_app_trigger(&self, request: &Incoming<'_>) -> Answer {
        let body = match read_body(request.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let field = |key: &str| -> Result<Option<&Value>, Answer> {
            match &body {
                Value::Null => Err(refuse(
                    400,
                    &format!("Cannot read properties of null (reading '{key}')"),
                )),
                Value::Object(map) => Ok(map.get(key)),
                _ => Ok(None),
            }
        };
        let bot_id = match field("botId") {
            Ok(value) => value.and_then(Value::as_str).unwrap_or("").to_owned(),
            Err(answer) => return answer,
        };
        let store = self.store();
        let Some(bot) = store.bot(&bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        drop(store);
        let app = match field("app") {
            Ok(value) => value
                .and_then(Value::as_str)
                .map(|app| crate::js::trim(app).to_lowercase())
                .unwrap_or_default(),
            Err(answer) => return answer,
        };
        match bot_may_watch_app(&bot, &app) {
            Ok(true) => {}
            Ok(false) => {
                return refuse(
                    403,
                    &format!(
                        "{} has not been given access to {}. Allow it in the bot's Access settings first.",
                        get_str(&bot, "name").unwrap_or("undefined"),
                        app_label(&app)
                    ),
                );
            }
            Err(message) => return refuse(400, &message),
        }
        match self.app_triggers().create() {
            Ok(trigger) => json_answer(201, json!({ "trigger": Value::Object(trigger) })),
            Err(failed) => failure(failed),
        }
    }

    /// `/api/app-triggers/{id}` and `/api/app-triggers/{id}/test`.
    fn app_trigger_item(&self, request: &Incoming<'_>, id: &str, action: Option<&str>) -> Answer {
        match (action, request.method, id) {
            (None, "GET", "events") => self.app_trigger_events(request),
            (None, "POST", "sync") => self.sync_app_triggers(),
            (Some("test"), "POST", _) => match self.app_triggers().run_now(id) {
                Ok(Some(result)) => json_answer(202, result),
                Ok(None) => refuse(404, "no such automation"),
                Err(failed) => failure(failed),
            },
            (None, "PATCH", _) => {
                let body = match read_body(request.body_slice()) {
                    Ok(body) => body,
                    Err(answer) => return answer,
                };
                let patch = match Patch::from_body(&body) {
                    Ok(patch) => patch,
                    Err(message) => return refuse(400, &message),
                };
                let mut store = self.store();
                let mut triggers = self.app_triggers();
                let mut host = self.webhook_host(&mut store);
                match triggers.update(id, patch, &mut host) {
                    Ok(Some(trigger)) => {
                        json_answer(200, json!({ "trigger": Value::Object(trigger) }))
                    }
                    Ok(None) => refuse(404, "no such automation"),
                    Err(failed) => failure(failed),
                }
            }
            (None, "DELETE", _) => {
                let mut store = self.store();
                let mut triggers = self.app_triggers();
                let mut host = self.webhook_host(&mut store);
                match triggers.remove(id, &mut host) {
                    Ok(true) => json_answer(200, json!({ "ok": true })),
                    Ok(false) => refuse(404, "no such automation"),
                    Err(failed) => failure(failed),
                }
            }
            _ => no_route(request),
        }
    }
}
