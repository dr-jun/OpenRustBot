//! Undo applied change cards (feature F42):
//! - `POST /api/threads/{id}/undo` (`server/routes/undo.ts`, `server/index.ts:9301-9351`)
//!
//! Not ported (`501`, before mutating state):
//! - Undoing an applied `routineRequest`, `webhookRequest`, `appTriggerRequest`, active
//!   `waitRequest`, `profileRequest`, `modelRequest`, `skillRequest`, `teamMemoryRequest`,
//!   `teamSetupRequest`, or `appSettingRequest` card.

use serde_json::{Value, json};

use crate::js::{get, get_str, truthy};
use crate::turn::App;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer, read_body};

pub(super) const ROUTES: &[RouteSpec] = &[RouteSpec {
    label: "POST /api/threads/{id}/undo",
    method: Some("POST"),
    pattern: RoutePattern::Exact(&[Seg::Lit("threads"), Seg::Id, Seg::Lit("undo")]),
    paired_allowed: true,
    handler: RouteHandler::Sync(|app, req, p| app.post_thread_undo(&req, p[0])),
}];

fn err_json(status: u16, msg: &str) -> Answer {
    json_answer(status, json!({ "error": msg }))
}

impl App {
    pub(super) fn post_thread_undo(&self, req: &Incoming<'_>, thread_id: &str) -> Answer {
        let body = match read_body(req.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let request_id = body.get("requestId").and_then(Value::as_str).unwrap_or("");
        if request_id.is_empty() {
            return err_json(400, "requestId is required");
        }
        // `cardAnswerRefusal(auth, threadId, requestId, "allow")` (`server/index.ts:1047-1061`).
        if !req.is_paired_session && req.is_service {
            return err_json(
                403,
                "A local service can only decline this request. Approve or answer it in OpenMausBot while signed in.",
            );
        }
        let mut store = self.store();
        let thread_owner_bot_id = store
            .bot_by_thread(thread_id)
            .and_then(|bot| get_str(bot, "id"))
            .map(str::to_owned);
        let messages = match store.messages_for(thread_id) {
            Ok(messages) => messages,
            Err(err) => return err_json(500, &err),
        };
        if req.is_paired_session
            && !req.is_admin
            && let Some(reviewed_card) = messages.iter().find_map(|msg| {
                let Value::Object(card) = get(msg, "card")? else {
                    return None;
                };
                if get_str(card, "requestId") == Some(request_id)
                    && (truthy(get(card, "teamMemoryRequest")) || truthy(get(card, "outsideWrite")))
                {
                    Some(card)
                } else {
                    None
                }
            })
        {
            if truthy(get(reviewed_card, "outsideWrite")) {
                return err_json(
                    403,
                    "Only a workspace admin can save what came in from outside.",
                );
            }
            return err_json(403, "Only a workspace admin can review shared team memory.");
        }

        let Some(message) = messages.iter().find(|candidate| {
            matches!(
                get(candidate, "card").and_then(Value::as_object),
                Some(card) if get_str(card, "requestId") == Some(request_id)
            )
        }) else {
            return err_json(404, "this change is no longer in the conversation");
        };
        let Some(Value::Object(card)) = get(message, "card") else {
            return err_json(404, "this change is no longer in the conversation");
        };
        let bot_id = get(message, "from")
            .and_then(Value::as_object)
            .and_then(|from| get_str(from, "botId"))
            .or(thread_owner_bot_id.as_deref());
        if bot_id.is_none() {
            return err_json(400, "this change has no valid owner");
        }
        if truthy(get(card, "waitRequest")) {
            if truthy(get(card, "undone")) {
                return json_answer(
                    200,
                    json!({ "ok": true, "undone": true, "alreadyUndone": true }),
                );
            }
            return Answer::NotPorted(
                "undoing an active waitRequest card (botWaits not ported)".to_owned(),
            );
        }
        for (field, label) in [
            ("routineRequest", "routineRequest"),
            ("webhookRequest", "webhookRequest"),
            ("appTriggerRequest", "appTriggerRequest"),
            ("profileRequest", "profileRequest"),
            ("modelRequest", "modelRequest"),
            ("skillRequest", "skillRequest"),
            ("teamMemoryRequest", "teamMemoryRequest"),
            ("teamSetupRequest", "teamSetupRequest"),
            ("appSettingRequest", "appSettingRequest"),
        ] {
            if truthy(get(card, field)) {
                return Answer::NotPorted(format!("undoing an applied {label} change card"));
            }
        }
        err_json(
            409,
            "Only a change that applied on its own can be undone here.",
        )
    }
}
