//! Webhook routes (`server/routes/webhooks.ts`, F26 / K210):
//!
//! - `GET /api/webhooks`, `POST /api/webhooks`
//! - `POST /api/webhooks/{id}/test`, `POST /api/webhooks/{id}/rotate`, `GET /api/webhooks/{id}/address`
//! - `PATCH /api/webhooks/{id}`, `DELETE /api/webhooks/{id}`
//!
//! Any other method on these paths passes the original's handler, and no later route of the
//! original takes it: `404 no route: METHOD PATH`. A paired session is not let in (A4b).

use serde_json::{Value, json};

use crate::js::{Obj, get_str};
use crate::turn::App;
use crate::visibility::{VisibleSet, webhook_visible};
use crate::webhooks::{Refusal, credential};

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer, read_body, refuse};

const HOOKS: &[Seg] = &[Seg::Lit("webhooks")];
const HOOK: &[Seg] = &[Seg::Lit("webhooks"), Seg::Id];
const HOOK_SUB: &[Seg] = &[Seg::Lit("webhooks"), Seg::Id, Seg::Id];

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
    spec!("GET /api/webhooks", "GET", HOOKS, |app, req, _| app
        .list_webhooks(&req)),
    spec!("POST /api/webhooks", "POST", HOOKS, |app, req, _| app
        .create_webhook(&req)),
    spec!("PUT /api/webhooks", "PUT", HOOKS, |_, req, _| no_route(
        &req
    )),
    spec!("PATCH /api/webhooks", "PATCH", HOOKS, |_, req, _| no_route(
        &req
    )),
    spec!("DELETE /api/webhooks", "DELETE", HOOKS, |_, req, _| {
        no_route(&req)
    }),
    spec!("GET /api/webhooks/{id}", "GET", HOOK, |app, req, p| app
        .webhook_item(&req, p[0], None)),
    spec!("POST /api/webhooks/{id}", "POST", HOOK, |app, req, p| app
        .webhook_item(&req, p[0], None)),
    spec!("PUT /api/webhooks/{id}", "PUT", HOOK, |app, req, p| app
        .webhook_item(&req, p[0], None)),
    spec!("PATCH /api/webhooks/{id}", "PATCH", HOOK, |app, req, p| app
        .webhook_item(&req, p[0], None)),
    spec!(
        "DELETE /api/webhooks/{id}",
        "DELETE",
        HOOK,
        |app, req, p| app.webhook_item(&req, p[0], None)
    ),
    spec!(
        "GET /api/webhooks/{id}/{action}",
        "GET",
        HOOK_SUB,
        |app, req, p| app.webhook_item(&req, p[0], Some(p[1]))
    ),
    spec!(
        "POST /api/webhooks/{id}/{action}",
        "POST",
        HOOK_SUB,
        |app, req, p| app.webhook_item(&req, p[0], Some(p[1]))
    ),
    spec!(
        "PUT /api/webhooks/{id}/{action}",
        "PUT",
        HOOK_SUB,
        |app, req, p| app.webhook_item(&req, p[0], Some(p[1]))
    ),
    spec!(
        "PATCH /api/webhooks/{id}/{action}",
        "PATCH",
        HOOK_SUB,
        |app, req, p| app.webhook_item(&req, p[0], Some(p[1]))
    ),
    spec!(
        "DELETE /api/webhooks/{id}/{action}",
        "DELETE",
        HOOK_SUB,
        |app, req, p| app.webhook_item(&req, p[0], Some(p[1]))
    ),
];

/// The original's last answer: no route took the request.
pub(super) fn no_route(request: &Incoming<'_>) -> Answer {
    refuse(
        404,
        &format!("no route: {} {}", request.method, request.path),
    )
}

/// A thrown `{ status, message }` as the original's handler answers it.
fn refusal(refused: Refusal) -> Answer {
    match refused {
        Refusal::Status(status, message) => refuse(status, &message),
        Refusal::NotPorted(reason) => Answer::NotPorted(reason),
    }
}

fn objects(items: Vec<Obj>) -> Value {
    Value::Array(items.into_iter().map(Value::Object).collect())
}

impl App {
    /// `GET /api/webhooks`: the webhooks this viewer sees, their attempts, and the receiver.
    fn list_webhooks(&self, request: &Incoming<'_>) -> Answer {
        let store = self.store();
        let seen = VisibleSet::new(&store.bots, request.viewer.clone());
        let webhooks = self.webhooks();
        let shown: Vec<Obj> = webhooks
            .list()
            .into_iter()
            .filter(|webhook| webhook_visible(webhook, &seen, &store.bots))
            .collect();
        let ids: Vec<&str> = shown
            .iter()
            .filter_map(|hook| get_str(hook, "id"))
            .collect();
        let attempts: Vec<Obj> = webhooks
            .list_attempts()
            .into_iter()
            .filter(|attempt| {
                seen.everything()
                    || get_str(attempt, "webhookId").is_some_and(|id| ids.contains(&id))
            })
            .collect();
        let body = json!({
            "webhooks": objects(shown.clone()),
            "attempts": objects(attempts),
            "ingress": self.webhook_ingress().to_json(),
        });
        json_answer(200, body)
    }

    /// The receiver's status and the address a secret makes (`withCredential`).
    fn with_credential(&self, mut answer: Obj, webhook: &Obj, secret: &str) -> Answer {
        let status = self.webhook_ingress();
        let endpoint = get_str(webhook, "endpointId").unwrap_or("");
        answer.insert("ingress".into(), status.to_json());
        answer.insert(
            "credential".into(),
            credential(&status.base_url, endpoint, secret),
        );
        json_answer(200, Value::Object(answer))
    }

    /// `POST /api/webhooks`.
    fn create_webhook(&self, request: &Incoming<'_>) -> Answer {
        let mut body = match read_body(request.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let mut store = self.store();
        let seen = VisibleSet::new(&store.bots, request.viewer.clone());
        // On a Team Cloud a webhook into a bot this admin may not see is answered as one into a bot
        // that does not exist.
        if let Value::Object(fields) = &mut body
            && !webhook_visible(fields, &seen, &store.bots)
        {
            fields.insert(
                "botId".into(),
                Value::String(uuid::Uuid::new_v4().to_string()),
            );
        }
        let mut webhooks = self.webhooks();
        let mut host = self.webhook_host(&mut store);
        match webhooks.create(&body, &mut host) {
            Ok((webhook, secret)) => {
                drop(webhooks);
                drop(store);
                let mut answer = Obj::new();
                answer.insert("webhook".into(), Value::Object(webhook.clone()));
                match self.with_credential(answer, &webhook, &secret) {
                    Answer::Json(_, text) => Answer::Json(201, text),
                    other => other,
                }
            }
            Err(refused) => refusal(refused),
        }
    }

    /// `/api/webhooks/{id}` and `/api/webhooks/{id}/{rotate,test,address}`.
    fn webhook_item(&self, request: &Incoming<'_>, id: &str, action: Option<&str>) -> Answer {
        if action.is_some_and(|action| !matches!(action, "rotate" | "test" | "address")) {
            return no_route(request);
        }
        let mut store = self.store();
        let seen = VisibleSet::new(&store.bots, request.viewer.clone());
        let mut webhooks = self.webhooks();
        let known = webhooks
            .list()
            .into_iter()
            .find(|webhook| get_str(webhook, "id") == Some(id));
        if known.is_some_and(|known| !webhook_visible(&known, &seen, &store.bots)) {
            return refuse(404, "no such webhook");
        }
        match (action, request.method) {
            (Some("test"), "POST") => {
                let payload = match read_body(request.body_slice()) {
                    Ok(body) => body,
                    Err(answer) => return answer,
                };
                let mut host = self.webhook_host(&mut store);
                match webhooks.test(id, payload, &mut host) {
                    Ok(Some(receipt)) => json_answer(202, Value::Object(receipt)),
                    Ok(None) => refuse(404, "no such webhook"),
                    Err(refused) => refusal(refused),
                }
            }
            (Some("rotate"), "POST") => {
                let mut host = self.webhook_host(&mut store);
                match webhooks.rotate_secret(id, &mut host) {
                    Ok(Some((webhook, secret))) => {
                        drop(webhooks);
                        drop(store);
                        let mut answer = Obj::new();
                        answer.insert("webhook".into(), Value::Object(webhook.clone()));
                        self.with_credential(answer, &webhook, &secret)
                    }
                    Ok(None) => refuse(404, "no such webhook"),
                    Err(refused) => refusal(refused),
                }
            }
            (Some("address"), "GET") => {
                let Some((webhook, secret)) = webhooks.current_secret(id) else {
                    return refuse(404, "no such webhook");
                };
                if !webhook_visible(&webhook, &seen, &store.bots) {
                    return refuse(404, "no such webhook");
                }
                let Some(secret) = secret else {
                    return json_answer(
                        404,
                        json!({ "error": "this address was made before addresses were kept", "kept": false }),
                    );
                };
                drop(webhooks);
                drop(store);
                let mut answer = Obj::new();
                answer.insert("webhook".into(), Value::Object(webhook.clone()));
                self.with_credential(answer, &webhook, &secret)
            }
            (None, "PATCH") => {
                let body = match read_body(request.body_slice()) {
                    Ok(body) => body,
                    Err(answer) => return answer,
                };
                let mut host = self.webhook_host(&mut store);
                match webhooks.update(id, &body, &mut host) {
                    Ok(Some(webhook)) => {
                        json_answer(200, json!({ "webhook": Value::Object(webhook) }))
                    }
                    Ok(None) => refuse(404, "no such webhook"),
                    Err(refused) => refusal(refused),
                }
            }
            (None, "DELETE") => {
                let mut host = self.webhook_host(&mut store);
                match webhooks.remove(id, &mut host) {
                    Ok(true) => json_answer(200, json!({ "ok": true })),
                    Ok(false) => refuse(404, "no such webhook"),
                    Err(refused) => refusal(refused),
                }
            }
            _ => no_route(request),
        }
    }
}
