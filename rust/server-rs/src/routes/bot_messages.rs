//! Bot message, interrupt, and approval/question respond routes (`server/routes/bot-messages.ts`,
//! `server/routes/threads.ts`).

use std::sync::Arc;

use openmausbot_runtime::send::parse_send_id;
use serde_json::{Value, json};

use crate::ask_question::{QUESTION_DISMISS_MESSAGE, is_persistent_question_card};
use crate::claude::AskBehavior;
use crate::js::{Obj, get, get_str, obj, stringify_raw, trim, truthy, utf16_len};
use crate::turn::{
    App, DirectSend, FollowUp, accept_direct_send, answer_request, deliver_late_question_answer,
};

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{
    Answer, BodySlice, NO_SUCH_BOT, asks_for, failed, is_id, json_answer, read_body, refuse,
};

pub(super) const PINNED_CLIENT_THREAD_ERROR: &str = "This bot has more than one thread. Update the OpenMausBot app on this device, then choose a thread and try again.";

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "POST /api/bots/{id}/messages",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("messages")]),
        paired_allowed: true,
        handler: RouteHandler::Async(|app, req, p| {
            Box::pin(app.send_message(
                p[0],
                req.body_slice(),
                req.is_paired_session,
                req.companion,
                req.sender,
            ))
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/interrupt",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("interrupt")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.interrupt(
                p[0],
                req.body_slice(),
                req.is_paired_session,
                req.companion,
                req.sender,
            )
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/respond",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("respond")]),
        paired_allowed: true,
        handler: RouteHandler::Async(|app, req, p| {
            Box::pin(async move {
                app.respond_bot(
                    p[0],
                    req.body_slice(),
                    req.is_paired_session,
                    req.is_admin,
                    req.actor_key.as_deref(),
                    req.session_id.as_deref(),
                    req.sender,
                )
                .await
            })
        }),
    },
    RouteSpec {
        label: "POST /api/threads/{id}/respond",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("threads"), Seg::Id, Seg::Lit("respond")]),
        paired_allowed: true,
        handler: RouteHandler::Async(|app, req, p| {
            Box::pin(async move {
                app.respond_thread(
                    p[0],
                    req.body_slice(),
                    req.is_paired_session,
                    req.is_admin,
                    req.actor_key.as_deref(),
                    req.session_id.as_deref(),
                    req.sender,
                )
                .await
            })
        }),
    },
];

impl App {
    /// `POST /api/bots/:id/interrupt`: the Stop button. A Stop that names a turn reaches it only
    /// while it is the thread's live turn; one that names none reaches whatever runs.
    ///
    /// Not ported, because nothing of them is: a routine's run, a room's turn, who may stop where
    /// several people write (Team Cloud `runOwners`).
    fn interrupt(
        &self,
        bot_id: &str,
        body: BodySlice<'_>,
        is_paired_session: bool,
        companion: bool,
        sender: Option<Value>,
    ) -> Answer {
        let mut store = self.store();
        let Some(bot) = store.bot(bot_id).cloned() else {
            return refuse(404, "no such bot");
        };
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let empty = Obj::new();
        let body = match &body {
            Value::Null => &empty,
            Value::Object(body) => body,
            _ => return refuse(400, "body must be a JSON object"),
        };
        // `requirePinnedClientThread` (`server/routes/pinned-client-thread.ts:9-15`):
        // absent `threadId` (`undefined`) is refused with 409 for paired sessions or companion
        // requests whenever the bot has more than one thread.
        if !body.contains_key("threadId")
            && (is_paired_session || companion)
            && store.tasks_len(bot_id) > 1
        {
            return refuse(409, PINNED_CLIENT_THREAD_ERROR);
        }
        let expected = match body.get("threadId") {
            None => None,
            Some(Value::String(thread)) if is_id(thread) => Some(thread.as_str()),
            Some(_) => return refuse(400, "threadId must be a task id"),
        };
        // The turn the person saw running. Once it is over the Stop is done: the turn after it is
        // not theirs to stop with it.
        let named = match body.get("turnId") {
            None => None,
            Some(Value::String(turn)) if !turn.is_empty() && utf16_len(turn) <= 200 => {
                Some(turn.as_str())
            }
            Some(_) => return refuse(400, "turnId must name a turn"),
        };
        let thread = match expected {
            Some(thread) if store.task_by_thread(bot_id, thread).is_some() => thread.to_owned(),
            Some(_) => {
                return refuse(409, "the bot switched tasks before it could be interrupted");
            }
            None => get_str(&bot, "threadId").unwrap_or("").to_owned(),
        };
        if named.is_some() && named != self.live_turn(&thread).as_deref() {
            return json_answer(200, json!({ "ok": true, "outcome": "already-stopped" }));
        }
        match crate::turn::stop_thread_for_person(self, &mut store, &thread, sender) {
            Ok(()) => json_answer(200, json!({ "ok": true })),
            Err(error) => refuse(500, &error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn respond_bot(
        self: &Arc<Self>,
        bot_id: &str,
        body: BodySlice<'_>,
        is_paired_session: bool,
        is_admin: bool,
        actor_key: Option<&str>,
        session_id: Option<&str>,
        sender: Option<Value>,
    ) -> Answer {
        let parsed = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let empty = Obj::new();
        let body = parsed.as_object().unwrap_or(&empty);
        let (thread_id, bot_name) = {
            let store = self.store();
            let Some(profile) = store.bot(bot_id) else {
                return refuse(404, NO_SUCH_BOT);
            };
            let thread_id = match body.get("threadId") {
                None => get_str(profile, "threadId").unwrap_or("").to_owned(),
                Some(Value::String(id)) if is_id(id) => id.clone(),
                Some(_) => return refuse(400, "threadId must be a task id"),
            };
            if store.task_by_thread(bot_id, &thread_id).is_none() {
                return refuse(404, "no such task");
            }
            let bot_name = get_str(profile, "name").unwrap_or("").to_owned();
            (thread_id, bot_name)
        };
        self.respond_to_card(
            Some((bot_id.to_owned(), bot_name)),
            &thread_id,
            body,
            is_paired_session,
            is_admin,
            actor_key,
            session_id,
            sender,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn respond_thread(
        self: &Arc<Self>,
        thread_id: &str,
        body: BodySlice<'_>,
        is_paired_session: bool,
        is_admin: bool,
        actor_key: Option<&str>,
        session_id: Option<&str>,
        sender: Option<Value>,
    ) -> Answer {
        let parsed = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let empty = Obj::new();
        let body = parsed.as_object().unwrap_or(&empty);
        let owner = self.store().bot_by_thread(thread_id).and_then(|bot| {
            Some((
                get_str(bot, "id")?.to_owned(),
                get_str(bot, "name").unwrap_or("").to_owned(),
            ))
        });
        self.respond_to_card(
            owner,
            thread_id,
            body,
            is_paired_session,
            is_admin,
            actor_key,
            session_id,
            sender,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn respond_to_card(
        self: &Arc<Self>,
        owner_bot: Option<(String, String)>,
        thread_id: &str,
        body: &Obj,
        is_paired_session: bool,
        is_admin: bool,
        actor_key: Option<&str>,
        session_id: Option<&str>,
        sender: Option<Value>,
    ) -> Answer {
        let Some(behavior) = body
            .get("behavior")
            .and_then(Value::as_str)
            .and_then(AskBehavior::parse)
        else {
            return refuse(400, "behavior must be allow, deny, or answer");
        };
        let request_id = match body.get("requestId") {
            None => "undefined".to_owned(),
            Some(Value::Null) => "null".to_owned(),
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            Some(other) => stringify_raw(other),
        };

        // `cardAnswerRefusal` (`server/index.ts:1047-1061`).
        if !is_paired_session && !is_admin && behavior != AskBehavior::Deny {
            return refuse(
                403,
                "A local service can only decline this request. Approve or answer it in OpenMausBot while signed in.",
            );
        }
        if is_paired_session && !is_admin {
            let mut store = self.store();
            if let Ok(messages) = store.messages_for(thread_id)
                && let Some(card) = messages.iter().find_map(|m| {
                    let c = get(m, "card")?.as_object()?;
                    (get_str(c, "requestId") == Some(request_id.as_str())).then_some(c)
                })
            {
                if truthy(get(card, "outsideWrite")) {
                    return refuse(
                        403,
                        "Only a workspace admin can save what came in from outside.",
                    );
                }
                if truthy(get(card, "teamMemoryRequest")) {
                    return refuse(403, "Only a workspace admin can review shared team memory.");
                }
            }
            if let Some(starter) = store.thread_starter(thread_id)
                && actor_key != Some(starter)
            {
                return refuse(
                    403,
                    "Only the person who started this conversation or sent this request, or a workspace admin, can answer this card.",
                );
            }
        }

        // `commandRememberRefusal` (`server/index.ts:4733-4739`).
        let remember_command = body.get("rememberCommand") == Some(&Value::Bool(true));
        if remember_command {
            if !is_admin {
                return refuse(
                    403,
                    "Only the owner or an admin can save bot-wide command permissions.",
                );
            }
            if behavior != AskBehavior::Allow
                || !self.has_pending_command_rule(thread_id, &request_id)
            {
                return refuse(
                    403,
                    "This live request does not contain a command that can be saved. Allow it once instead.",
                );
            }
        }

        let pending = {
            let mut store = self.store();
            match store.messages_for(thread_id) {
                Ok(messages) => messages
                    .iter()
                    .find(|m| {
                        get(m, "card")
                            .and_then(Value::as_object)
                            .and_then(|c| get_str(c, "requestId"))
                            == Some(request_id.as_str())
                    })
                    .cloned(),
                Err(error) => return failed(error),
            }
        };
        let pending_card = pending
            .as_ref()
            .and_then(|m| get(m, "card").and_then(Value::as_object));

        if let Some(card) = pending_card {
            for proposal in [
                "routineRequest",
                "skillRequest",
                "profileRequest",
                "modelRequest",
                "teamSetupRequest",
                "mcpRequest",
                "quotaSwitch",
                "lendingLift",
                "accessRequest",
            ] {
                if truthy(get(card, proposal)) {
                    return Answer::NotPorted(format!("answering a {proposal} card"));
                }
            }
        }

        // `dismissQuestionCard` (`server/card-dismissal.ts:5-18`).
        if is_persistent_question_card(pending_card)
            && (body.get("dismiss") == Some(&Value::Bool(true))
                || body.get("message").and_then(Value::as_str) == Some(QUESTION_DISMISS_MESSAGE))
        {
            let Some(msg) = &pending else {
                return refuse(404, "this question is no longer available");
            };
            let Some(card) = pending_card else {
                return refuse(404, "this question is no longer available");
            };
            if get_str(card, "answered") != Some("answer") || truthy(get(card, "dismissed")) {
                return refuse(409, "answer this question before dismissing it");
            }
            let mut patched = card.clone();
            patched.insert("dismissed".into(), Value::Bool(true));
            let msg_id = get_str(msg, "id").unwrap_or("");
            if let Err(error) = self.store().patch_message(
                thread_id,
                msg_id,
                obj(json!({ "card": Value::Object(patched) })),
            ) {
                return failed(error);
            }
            return json_answer(200, json!({ "ok": true, "dismissed": true }));
        }

        if owner_bot.is_none() && pending.is_none() {
            return refuse(404, "nothing is waiting on an answer in this conversation");
        }

        let card_was_open = pending_card.is_some_and(|card| {
            !truthy(get(card, "answered"))
                && !truthy(get(card, "dismissed"))
                && !truthy(get(card, "expired"))
        });
        let answerer = if !is_paired_session {
            json!({ "kind": if is_admin { "loopback" } else { "worker" } })
        } else {
            let name = sender
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|s| get_str(s, "name"))
                .filter(|n| !n.is_empty())
                .unwrap_or("Signed-in user");
            let mut map = obj(json!({ "kind": "session", "name": name }));
            if let Some(person) = actor_key {
                map.insert("person".into(), Value::String(person.to_owned()));
            }
            Value::Object(map)
        };
        let stamp_answered_by = || -> Result<(), String> {
            if !card_was_open {
                return Ok(());
            }
            let mut store = self.store();
            let target = store
                .messages_for(thread_id)?
                .iter()
                .find(|m| {
                    get(m, "card")
                        .and_then(Value::as_object)
                        .and_then(|c| get_str(c, "requestId"))
                        == Some(request_id.as_str())
                })
                .and_then(|m| {
                    let id = get_str(m, "id")?.to_owned();
                    let card = get(m, "card")?.as_object()?.clone();
                    Some((id, card))
                });
            if let Some((msg_id, mut card)) = target
                && get(&card, "answeredBy").is_none()
                && get_str(&card, "answered") != Some("unavailable")
                && (truthy(get(&card, "answered")) || truthy(get(&card, "dismissed")))
            {
                card.insert("answeredBy".into(), answerer.clone());
                store.patch_message(
                    thread_id,
                    &msg_id,
                    obj(json!({ "card": Value::Object(card) })),
                )?;
            }
            Ok(())
        };

        let decision_actor = if !is_paired_session {
            json!({ "kind": if is_admin { "loopback" } else { "worker" } })
        } else {
            let label = sender
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|s| get_str(s, "name"))
                .filter(|n| !n.is_empty())
                .unwrap_or("Signed-in user");
            json!({
                "kind": "session",
                "sessionId": session_id.unwrap_or(""),
                "label": label,
            })
        };
        let always = body.get("always") == Some(&Value::Bool(true));
        let message = body.get("message").and_then(Value::as_str);
        let outcome = match answer_request(
            self,
            thread_id,
            &request_id,
            behavior,
            message,
            owner_bot.clone(),
            always,
            remember_command,
            Some(decision_actor),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => return failed(error),
        };
        if outcome == "unavailable"
            && is_persistent_question_card(pending_card)
            && behavior == AskBehavior::Answer
        {
            let Some(pending_id) = pending.as_ref().and_then(|m| get_str(m, "id")) else {
                return json_answer(
                    404,
                    json!({
                        "error": "this question is no longer available",
                        "errorKey": "serverError.chat.questionGone",
                    }),
                );
            };
            let answer = message.map(trim).unwrap_or("");
            if answer.is_empty() {
                return refuse(400, "a question answer is required");
            }
            let Some((bot_id, _)) = owner_bot else {
                return json_answer(
                    409,
                    json!({
                        "error": "the bot that asked this question is no longer available",
                        "errorKey": "serverError.chat.askerGone",
                    }),
                );
            };
            let late_res = deliver_late_question_answer(
                self,
                &bot_id,
                thread_id,
                &request_id,
                answer,
                pending_id,
                sender,
                card_was_open.then(|| answerer.clone()),
            )
            .await;
            if let Err(error) = stamp_answered_by() {
                return failed(error);
            }
            return match late_res {
                Ok(()) => json_answer(
                    200,
                    json!({ "ok": true, "outcome": "answered", "late": true }),
                ),
                Err(error) if error.status == Some(501) => Answer::NotPorted(error.message),
                Err(error) => match error.code {
                    Some(code) => json_answer(
                        error.status.unwrap_or(409),
                        json!({ "error": error.message, "code": code }),
                    ),
                    None => refuse(409, &error.message),
                },
            };
        }
        if let Err(error) = stamp_answered_by() {
            return failed(error);
        }
        json_answer(200, json!({ "ok": true, "outcome": outcome }))
    }

    async fn send_message(
        self: &Arc<Self>,
        bot_id: &str,
        body: BodySlice<'_>,
        is_paired_session: bool,
        companion: bool,
        sender: Option<Value>,
    ) -> Answer {
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Some(body) = body.as_object() else {
            return refuse(400, "body must be a JSON object");
        };
        let follow_up = match FollowUp::parse(body.get("followUp")) {
            Ok(follow_up) => follow_up,
            Err(msg) => return refuse(400, msg),
        };
        if follow_up.is_some() && (asks_for(body, "widgetAction") || asks_for(body, "appMessage")) {
            return refuse(
                400,
                "only a typed message can choose how it meets the running turn",
            );
        }
        const NOT_PORTED: [&str; 8] = [
            "widgetAction",
            "appMessage",
            "pointed",
            "openPage",
            "mentions",
            "replyToId",
            "dataContext",
            "attachments",
        ];
        if let Some(key) = NOT_PORTED.iter().find(|key| asks_for(body, key)) {
            return Answer::NotPorted(format!(
                "a message with \"{key}\": only a typed message is ported"
            ));
        }
        // `messageTextRefusal`.
        let text = match body.get("text") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) if text.contains('\0') => {
                return refuse(400, "text must not contain a null byte");
            }
            Some(Value::String(text)) => trim(text).to_owned(),
            Some(_) => return refuse(400, "text must be a string"),
        };
        if text.is_empty() {
            return refuse(400, "text required");
        }
        let (open_thread, tasks_len) = {
            let store = self.store();
            let Some(bot) = store.bot(bot_id) else {
                return refuse(404, NO_SUCH_BOT);
            };
            (
                get_str(bot, "threadId").unwrap_or("").to_owned(),
                store.tasks_len(bot_id),
            )
        };
        // `requirePinnedClientThread` (`server/routes/pinned-client-thread.ts:9-15`):
        if !body.contains_key("threadId") && (is_paired_session || companion) && tasks_len > 1 {
            return refuse(409, PINNED_CLIENT_THREAD_ERROR);
        }
        let thread_id = match body.get("threadId") {
            None => open_thread,
            Some(Value::String(thread_id)) if is_id(thread_id) => thread_id.clone(),
            Some(_) => return refuse(400, "threadId must be a task id"),
        };
        match body.get("mode") {
            None => {}
            Some(Value::String(mode)) if mode == "chat" => {}
            Some(Value::String(mode)) if mode == "goal" => {
                return Answer::NotPorted("a goal".to_owned());
            }
            Some(_) => return refuse(400, "mode must be chat or goal"),
        }
        let send_id = match parse_send_id(body.get("sendId")) {
            Ok(send_id) => send_id,
            Err(error) => return refuse(error.status.unwrap_or(400), &error.message),
        };
        match accept_direct_send(
            self,
            DirectSend {
                bot_id: bot_id.to_owned(),
                thread_id,
                text,
                send_id,
                sender,
                follow_up,
                is_person: true,
                ..DirectSend::default()
            },
        )
        .await
        {
            Ok(receipt) => json_answer(202, receipt),
            Err(error) if error.status == Some(501) => Answer::NotPorted(error.message),
            Err(error) => match error.code {
                Some(code) => json_answer(
                    error.status.unwrap_or(500),
                    json!({ "error": error.message, "code": code }),
                ),
                None => refuse(error.status.unwrap_or(500), &error.message),
            },
        }
    }
}
