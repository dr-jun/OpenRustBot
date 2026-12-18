//! Chat cards and sign-in handoff cards (feature F13):
//! - `PATCH /api/bots/{bot}/cards/{message}` (`server/index.ts:14697-14729`)
//! - `GET /api/bots/{bot}/sign-in-cards/{message}/save-login` (`server/routes/sign-in-cards.ts`)
//! - `GET /api/bots/{bot}/sign-in-cards/{message}/saved-logins` (`server/routes/sign-in-cards.ts`)
//! - `POST /api/bots/{bot}/sign-in-cards/{message}/done` (`server/routes/sign-in-cards.ts`)
//! - `POST /api/bots/{bot}/sign-in-cards/{message}/cancel` (`server/routes/sign-in-cards.ts`)
//! - `POST /api/bots/{bot}/sign-in-cards/{message}/save-login` (`server/routes/sign-in-cards.ts`)
//! - `POST /api/bots/{bot}/sign-in-cards/{message}/use-login` (`server/routes/sign-in-cards.ts`)
//!
//! Wrong methods on these paths (such as `GET .../sign-in-cards/.../cancel`) fall through to
//! `is_owned_path_shape` and return `404 {"error":"no route: ..."}`, matching the original.

use serde_json::{Map, Value, json};

use crate::js::{Obj, clean, get, get_str, now_ms, slice_utf16, trim, truthy};
use crate::login_site::{login_site, plain_host};
use crate::memory_upkeep::json::Js;
use crate::store::Store;
use crate::turn::App;
use crate::vault::{Bots, Login, LoginPatch, NewLogin, Vault};
use crate::visibility::VisibleSet;

use super::mcp_servers::{field, no_store, read_js_body};
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::vault_logins::{parse_login_fields, parse_totp_field};
use super::{Answer, Incoming, is_id, json_answer, read_body};

const BODY_LIMIT_DEFAULT: usize = 1_000_000;
const BODY_LIMIT_LOGIN: usize = 16_384;
const CHOICES_MAX: usize = 5;
const HANDOFF_NOTE_MAX: usize = 400;

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "PATCH /api/bots/{id}/cards/{messageId}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("cards"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.patch_card(&req, p[0], p[1])),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/sign-in-cards/{messageId}/save-login",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("sign-in-cards"),
            Seg::Id,
            Seg::Lit("save-login"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.sign_in_card_save_target(&req, p[0], p[1])),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/sign-in-cards/{messageId}/saved-logins",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("sign-in-cards"),
            Seg::Id,
            Seg::Lit("saved-logins"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.sign_in_card_saved_logins(&req, p[0], p[1])),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/sign-in-cards/{messageId}/done",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("sign-in-cards"),
            Seg::Id,
            Seg::Lit("done"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.sign_in_card_settle(&req, p[0], p[1], "done")
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/sign-in-cards/{messageId}/cancel",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("sign-in-cards"),
            Seg::Id,
            Seg::Lit("cancel"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.sign_in_card_settle(&req, p[0], p[1], "cancelled")
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/sign-in-cards/{messageId}/save-login",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("sign-in-cards"),
            Seg::Id,
            Seg::Lit("save-login"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.sign_in_card_save_login(&req, p[0], p[1])),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/sign-in-cards/{messageId}/use-login",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("sign-in-cards"),
            Seg::Id,
            Seg::Lit("use-login"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.sign_in_card_use_login(&req, p[0], p[1])),
    },
];

fn err_json(status: u16, msg: &str) -> Answer {
    json_answer(status, json!({ "error": msg }))
}

fn user_error_json(status: u16, msg: &str, key: &str) -> Answer {
    json_answer(status, json!({ "error": msg, "errorKey": key }))
}

fn hidden_sign_in() -> Answer {
    err_json(404, "no such sign-in request")
}

fn is_application_json(req: &Incoming<'_>) -> bool {
    let raw = req.content_type.as_deref().unwrap_or("");
    let media_type = raw.split(';').next().unwrap_or("");
    trim(media_type).eq_ignore_ascii_case("application/json")
}

fn query_param(query: &str, name: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

fn js_to_string(value: Option<&Js>) -> Result<String, Answer> {
    match value {
        None | Some(Js::Undefined) | Some(Js::Null) => Ok(String::new()),
        Some(Js::Str(s)) => Ok(s.clone()),
        Some(Js::Num(n)) => Ok(Js::Num(*n).stringify(false)),
        Some(Js::Bool(b)) => Ok(b.to_string()),
        Some(Js::Arr(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(js_to_string(Some(item))?);
            }
            Ok(out.join(","))
        }
        Some(Js::Obj(entries)) => {
            if entries.iter().any(|(k, _)| k == "toString") {
                return Err(err_json(500, "Cannot convert object to primitive value"));
            }
            Ok("[object Object]".to_owned())
        }
    }
}

fn card_answerer(req: &Incoming<'_>) -> Value {
    if !req.is_paired_session {
        if req.is_service {
            json!({ "kind": "worker" })
        } else {
            json!({ "kind": "loopback" })
        }
    } else {
        let name = req
            .sender
            .as_ref()
            .and_then(|s| s.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Signed-in user");
        let mut obj = Map::new();
        obj.insert("kind".into(), Value::String("session".into()));
        obj.insert("name".into(), Value::String(name.into()));
        if let Some(person) = req.actor_key.as_deref() {
            obj.insert("person".into(), Value::String(person.into()));
        }
        Value::Object(obj)
    }
}

fn is_js_ws(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{feff}'
}

/// `handoffNote(raw)` (`packages/phone-protocol/src/sign-in-request.ts:121-125`).
fn handoff_note(raw: Option<&Js>) -> Option<String> {
    let Js::Str(text) = raw? else {
        return None;
    };
    let mut collapsed = String::new();
    let mut pending_space = false;
    for ch in text.chars() {
        if is_js_ws(ch) {
            if !collapsed.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                collapsed.push(' ');
                pending_space = false;
            }
            collapsed.push(ch);
        }
    }
    let clipped = slice_utf16(&collapsed, 0, HANDOFF_NOTE_MAX);
    if clipped.is_empty() {
        None
    } else {
        Some(clipped)
    }
}

fn sign_in_outcome(card: &Obj) -> Option<&'static str> {
    if get(card, "done") == Some(&Value::Bool(true)) {
        Some("done")
    } else if get(card, "cancelled") == Some(&Value::Bool(true)) {
        Some("cancelled")
    } else if get(card, "expired") == Some(&Value::Bool(true)) {
        Some("expired")
    } else {
        None
    }
}

fn is_truthy_field(obj: &Obj, key: &str) -> bool {
    truthy(get(obj, key))
}

/// `signInMessage(botId, threadId, messageId)` (`server/index.ts:11426-11432`).
/// On personal servers `groups` is always empty, so `connectorThread` checks the bot's main thread
/// and task threads.
fn sign_in_message(
    store: &mut Store,
    bot_id: &str,
    thread_id: &str,
    message_id: &str,
) -> Option<Obj> {
    let bot = store.bot(bot_id)?;
    let owns_thread = get_str(bot, "threadId") == Some(thread_id)
        || store.task_by_thread(bot_id, thread_id).is_some();
    if !owns_thread {
        return None;
    }
    let path = store.active_path(thread_id).ok()?;
    let msg = path
        .into_iter()
        .find(|candidate| get_str(candidate, "id") == Some(message_id))?;
    if get_str(&msg, "kind") != Some("signin") {
        return None;
    }
    if !matches!(get(&msg, "signIn"), Some(Value::Object(_))) {
        return None;
    }
    Some(msg)
}

fn card_bots(bots: &[Obj], bot_id: &str) -> Vec<String> {
    let mut out = vec![bot_id.to_owned()];
    let profile = bots
        .iter()
        .find(|b| get_str(b, "id") == Some(bot_id))
        .and_then(|b| get_str(b, "browserProfile"))
        .filter(|p| !p.is_empty() && *p != "guest");
    if let Some(profile) = profile {
        for b in bots {
            if let Some(id) = get_str(b, "id")
                && id != bot_id
                && get_str(b, "browserProfile") == Some(profile)
            {
                out.push(id.to_owned());
            }
        }
    }
    out
}

fn login_matches_host(login: &Login, page_host: &str) -> bool {
    let host = plain_host(page_host);
    login.hosts.iter().any(|h| h == &host) || (!login.exact_host && login_site(&host) == login.site)
}

fn login_usable_by(login: &Login, bot_ids: &[String]) -> bool {
    match &login.bots {
        Bots::All => true,
        Bots::Some(allowed) => bot_ids.iter().all(|id| allowed.iter().any(|a| a == id)),
    }
}

fn parse_card_host(card: &Obj) -> Option<String> {
    let raw_url = get_str(card, "url")?;
    let parsed = url::Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?;
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

fn open_browser_card(
    store: &mut Store,
    bot_id: &str,
    thread_id: &str,
    message_id: &str,
) -> Option<Obj> {
    let msg = sign_in_message(store, bot_id, thread_id, message_id)?;
    let Value::Object(card) = get(&msg, "signIn")? else {
        return None;
    };
    if get_str(card, "place") != Some("browser")
        || is_truthy_field(card, "superseded")
        || is_truthy_field(card, "answeredInChat")
        || is_truthy_field(card, "stopped")
        || sign_in_outcome(card).is_some()
    {
        return None;
    }
    Some(card.clone())
}

fn sign_in_card_page(
    store: &mut Store,
    bot_id: &str,
    thread_id: &str,
    message_id: &str,
) -> Result<(Obj, String), Answer> {
    let bot_exists = store.bot(bot_id).is_some();
    let msg = sign_in_message(store, bot_id, thread_id, message_id);
    let card = match (bot_exists, msg.as_ref().and_then(|m| get(m, "signIn"))) {
        (true, Some(Value::Object(card))) => card.clone(),
        _ => return Err(hidden_sign_in()),
    };
    if is_truthy_field(&card, "superseded") {
        return Err(err_json(
            409,
            "this sign-in request was superseded by a newer one",
        ));
    }
    if sign_in_outcome(&card).is_some() || is_truthy_field(&card, "answeredInChat") {
        return Err(err_json(409, "this sign-in request was already answered"));
    }
    let Some(card_host) = parse_card_host(&card) else {
        return Err(err_json(
            409,
            "this sign-in request has no page address to save a login for",
        ));
    };
    Ok((card, card_host))
}

fn settle_in_store(
    store: &mut Store,
    bot_id: &str,
    thread_id: &str,
    message_id: &str,
    outcome: &'static str,
    saved_site: Option<&str>,
    raw_note: Option<&Js>,
) -> Answer {
    let bot_exists = store.bot(bot_id).is_some();
    let msg = sign_in_message(store, bot_id, thread_id, message_id);
    let (msg_id, card) = match (bot_exists, msg) {
        (true, Some(m)) => match get(&m, "signIn") {
            Some(Value::Object(card)) => (
                get_str(&m, "id").unwrap_or(message_id).to_owned(),
                card.clone(),
            ),
            _ => {
                return user_error_json(
                    404,
                    "no such sign-in request",
                    "serverError.signIn.requestMissing",
                );
            }
        },
        _ => {
            return user_error_json(
                404,
                "no such sign-in request",
                "serverError.signIn.requestMissing",
            );
        }
    };
    if is_truthy_field(&card, "superseded") {
        return user_error_json(
            409,
            "this sign-in request was superseded by a newer one",
            "serverError.signIn.requestReplaced",
        );
    }
    if is_truthy_field(&card, "answeredInChat") {
        return user_error_json(
            409,
            "this sign-in request was already answered in the chat",
            "serverError.signIn.answeredInChat",
        );
    }
    let settled = sign_in_outcome(&card);
    if let Some(prev) = settled
        && prev != outcome
    {
        return match prev {
            "done" => user_error_json(
                409,
                "this sign-in request was already marked done",
                "serverError.signIn.alreadyDone",
            ),
            "expired" => user_error_json(
                409,
                "this request already expired",
                "serverError.signIn.expired",
            ),
            _ => user_error_json(
                409,
                "this sign-in request was already cancelled",
                "serverError.signIn.alreadyCancelled",
            ),
        };
    }
    if settled.is_some() && is_truthy_field(&card, "resumed") {
        let mut resp = Map::new();
        resp.insert(outcome.into(), Value::Bool(true));
        resp.insert("resumed".into(), Value::Bool(true));
        return json_answer(200, Value::Object(resp));
    }
    let saved_login = saved_site
        .map(str::to_owned)
        .or_else(|| get_str(&card, "savedLogin").map(str::to_owned));
    let note = if settled.is_some() {
        get_str(&card, "note").map(str::to_owned)
    } else {
        handoff_note(raw_note).or_else(|| get_str(&card, "note").map(str::to_owned))
    };
    let mut next_card = card.clone();
    if outcome == "done" {
        next_card.insert("done".into(), Value::Bool(true));
    } else {
        next_card.insert("cancelled".into(), Value::Bool(true));
    }
    if let Some(ref s) = saved_login
        && !s.is_empty()
    {
        next_card.insert("savedLogin".into(), Value::String(s.clone()));
    }
    if let Some(ref n) = note
        && !n.is_empty()
    {
        next_card.insert("note".into(), Value::String(n.clone()));
    }
    let mut patch = Obj::new();
    patch.insert("signIn".into(), Value::Object(next_card));
    if let Err(err) = store.patch_message(thread_id, &msg_id, patch) {
        return err_json(500, &err);
    }
    let mut resp = Map::new();
    resp.insert(outcome.into(), Value::Bool(true));
    resp.insert("resumed".into(), Value::Bool(false));
    if let Some(ref s) = saved_login
        && !s.is_empty()
    {
        resp.insert("saved".into(), Value::Bool(true));
        resp.insert("site".into(), Value::String(s.clone()));
    }
    json_answer(200, Value::Object(resp))
}

fn vault_choices_for(
    vault: &Vault,
    store: &mut Store,
    bot_id: &str,
    thread_id: &str,
    message_id: &str,
) -> Vec<Login> {
    let Some(card) = open_browser_card(store, bot_id, thread_id, message_id) else {
        return Vec::new();
    };
    let Some(host) = parse_card_host(&card) else {
        return Vec::new();
    };
    let bots = card_bots(&store.bots, bot_id);
    let mut logins = vault.logins();
    logins.sort_by(|a, b| {
        crate::message_file::locale_compare(&a.site, &b.site)
            .then_with(|| crate::message_file::locale_compare(&a.username, &b.username))
    });
    logins
        .into_iter()
        .filter(|login| login_matches_host(login, &host) && !login_usable_by(login, &bots))
        .take(CHOICES_MAX)
        .collect()
}

impl App {
    pub(super) fn patch_card(&self, req: &Incoming<'_>, bot_id: &str, message_id: &str) -> Answer {
        let body = match read_body(req.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Value::Object(map) = body else {
            return err_json(400, "body must be a JSON object");
        };
        let mut store = self.store();
        let Some(profile) = store.bot(bot_id).cloned() else {
            return err_json(404, "no such bot");
        };
        let thread_id = match map.get("threadId") {
            None => get_str(&profile, "threadId").unwrap_or("").to_owned(),
            Some(Value::String(s)) if is_id(s) => s.clone(),
            Some(_) => return err_json(400, "threadId must be a task id"),
        };
        let Some(task_bot) = store.project_bot_for_task(bot_id, &thread_id) else {
            return err_json(404, "no such task");
        };
        let resolved_thread = get_str(&task_bot, "threadId")
            .unwrap_or(&thread_id)
            .to_owned();
        let messages = match store.messages_for(&resolved_thread) {
            Ok(messages) => messages,
            Err(err) => return err_json(500, &err),
        };
        let existing = messages
            .iter()
            .find(|msg| get_str(msg, "id") == Some(message_id));
        let Some(Value::Object(existing_card)) = existing.and_then(|m| get(m, "card")) else {
            return err_json(404, "no such card");
        };
        if is_truthy_field(existing_card, "requestId") {
            return err_json(
                409,
                "request cards must be answered through the approval endpoint",
            );
        }
        if map
            .keys()
            .any(|k| k != "answered" && k != "dismissed" && k != "threadId")
        {
            return err_json(400, "only answered and dismissed may be changed");
        }
        let answered = match map.get("answered") {
            None => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return err_json(400, "answered must be a string"),
        };
        let dismissed = match map.get("dismissed") {
            None => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => return err_json(400, "dismissed must be true or false"),
        };
        let mut next_card = existing_card.clone();
        if let Some(ref ans) = answered {
            next_card.insert("answered".into(), Value::String(ans.clone()));
        }
        if let Some(dis) = dismissed {
            next_card.insert("dismissed".into(), Value::Bool(dis));
        }
        if answered.is_some() {
            next_card.insert("answeredBy".into(), card_answerer(req));
        }
        let mut patch = Obj::new();
        patch.insert("card".into(), Value::Object(next_card));
        let patched = match store.patch_message(&resolved_thread, message_id, patch) {
            Ok(Some(msg)) => clean(&Value::Object(msg)),
            Ok(None) => Value::Null,
            Err(err) => return err_json(500, &err),
        };
        json_answer(200, json!({ "message": patched }))
    }

    pub(super) fn sign_in_card_save_target(
        &self,
        req: &Incoming<'_>,
        bot_id: &str,
        message_id: &str,
    ) -> Answer {
        let thread_id = query_param(req.query, "threadId").unwrap_or_default();
        let mut store = self.store();
        let visible = VisibleSet::new(&store.bots, req.viewer.clone());
        if !visible.thread(&thread_id, &store.bots) {
            return hidden_sign_in();
        }
        match sign_in_card_page(&mut store, bot_id, &thread_id, message_id) {
            Ok((_card, card_host)) => json_answer(200, json!({ "site": login_site(&card_host) })),
            Err(answer) => answer,
        }
    }

    pub(super) fn sign_in_card_saved_logins(
        &self,
        req: &Incoming<'_>,
        bot_id: &str,
        message_id: &str,
    ) -> Answer {
        let thread_id = query_param(req.query, "threadId").unwrap_or_default();
        let mut store = self.store();
        let visible = VisibleSet::new(&store.bots, req.viewer.clone());
        if !visible.thread(&thread_id, &store.bots) {
            return no_store(200, &json!({ "choices": [] }));
        }
        let vault = match Vault::read(self.data_dir()) {
            Ok(vault) => vault,
            Err(reason) => return Answer::NotPorted(reason),
        };
        if vault.has_member_file() {
            return Answer::NotPorted("a Vault beside a Team Cloud's members' secrets".to_owned());
        }
        let choices: Vec<Value> =
            vault_choices_for(&vault, &mut store, bot_id, &thread_id, message_id)
                .into_iter()
                .map(|login| {
                    let name = if login.username.is_empty() {
                        login.site
                    } else {
                        login.username
                    };
                    json!({ "id": login.id, "name": name })
                })
                .collect();
        no_store(200, &json!({ "choices": choices }))
    }

    pub(super) fn sign_in_card_settle(
        &self,
        req: &Incoming<'_>,
        bot_id: &str,
        message_id: &str,
        outcome: &'static str,
    ) -> Answer {
        let body = match read_js_body(req, BODY_LIMIT_DEFAULT) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        if matches!(body, Js::Null) {
            return err_json(500, "Cannot read properties of null (reading 'threadId')");
        }
        let thread_id = match js_to_string(field(&body, "threadId")) {
            Ok(id) => id,
            Err(answer) => return answer,
        };
        let note = field(&body, "note");
        let mut store = self.store();
        let visible = VisibleSet::new(&store.bots, req.viewer.clone());
        if !visible.thread(&thread_id, &store.bots) {
            return hidden_sign_in();
        }
        settle_in_store(
            &mut store, bot_id, &thread_id, message_id, outcome, None, note,
        )
    }

    pub(super) fn sign_in_card_save_login(
        &self,
        req: &Incoming<'_>,
        bot_id: &str,
        message_id: &str,
    ) -> Answer {
        if !is_application_json(req) {
            return err_json(415, "content-type must be application/json");
        }
        let body = match read_js_body(req, BODY_LIMIT_LOGIN) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let fields = match body {
            Js::Obj(_) => body,
            _ => Js::Obj(Vec::new()),
        };
        let thread_id = match js_to_string(field(&fields, "threadId")) {
            Ok(id) => id,
            Err(answer) => return answer,
        };
        let mut store = self.store();
        let visible = VisibleSet::new(&store.bots, req.viewer.clone());
        if !visible.thread(&thread_id, &store.bots) {
            return hidden_sign_in();
        }
        let (username, password) = match parse_login_fields(&fields, true) {
            Ok(parsed) => parsed,
            Err(error) => return err_json(400, error),
        };
        let totp = match parse_totp_field(field(&fields, "totp")) {
            Ok(parsed) => parsed,
            Err(error) => return err_json(400, error),
        };
        let (_card, card_host) = match sign_in_card_page(&mut store, bot_id, &thread_id, message_id)
        {
            Ok(page) => page,
            Err(answer) => return answer,
        };
        let vault = match Vault::read(self.data_dir()) {
            Ok(vault) => vault,
            Err(reason) => return Answer::NotPorted(reason),
        };
        if vault.has_member_file() {
            return Answer::NotPorted("a Vault beside a Team Cloud's members' secrets".to_owned());
        }
        let site = login_site(&card_host);
        let bots = card_bots(&store.bots, bot_id);
        let input = NewLogin {
            site: site.clone(),
            hosts: vec![card_host],
            exact_host: false,
            username: username.unwrap_or_default(),
            password: password.unwrap_or_default(),
            totp: totp.flatten(),
            bots: Bots::Some(bots),
        };
        let (_summary, next_vault) =
            vault.login_created_with_source(input, crate::js::new_id(), now_ms() as f64, "card");
        if let Err(reason) = next_vault.store(self.data_dir()) {
            return Answer::NotPorted(reason);
        }
        settle_in_store(
            &mut store,
            bot_id,
            &thread_id,
            message_id,
            "done",
            Some(&site),
            None,
        )
    }

    pub(super) fn sign_in_card_use_login(
        &self,
        req: &Incoming<'_>,
        bot_id: &str,
        message_id: &str,
    ) -> Answer {
        if !is_application_json(req) {
            return err_json(415, "content-type must be application/json");
        }
        let body = match read_js_body(req, BODY_LIMIT_LOGIN) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let fields = match body {
            Js::Obj(_) => body,
            _ => Js::Obj(Vec::new()),
        };
        let thread_id = match js_to_string(field(&fields, "threadId")) {
            Ok(id) => id,
            Err(answer) => return answer,
        };
        let mut store = self.store();
        let visible = VisibleSet::new(&store.bots, req.viewer.clone());
        if !visible.thread(&thread_id, &store.bots) {
            return hidden_sign_in();
        }
        let vault = match Vault::read(self.data_dir()) {
            Ok(vault) => vault,
            Err(reason) => return Answer::NotPorted(reason),
        };
        if vault.has_member_file() {
            return Answer::NotPorted("a Vault beside a Team Cloud's members' secrets".to_owned());
        }
        let wanted_id = match field(&fields, "loginId") {
            Some(Js::Str(s)) => Some(s.as_str()),
            _ => None,
        };
        let choices = vault_choices_for(&vault, &mut store, bot_id, &thread_id, message_id);
        let Some(login) = wanted_id.and_then(|id| choices.into_iter().find(|one| one.id == id))
        else {
            return err_json(
                404,
                "That saved login is gone, or this sign-in request was already answered.",
            );
        };
        if let Bots::Some(existing_bots) = &login.bots {
            let mut next_bots = existing_bots.clone();
            for id in card_bots(&store.bots, bot_id) {
                if !next_bots.contains(&id) {
                    next_bots.push(id);
                }
            }
            let patch = LoginPatch {
                bots: Some(Bots::Some(next_bots)),
                ..LoginPatch::default()
            };
            if let crate::vault::Updated::Done(_, next_vault) =
                vault.login_updated(&login.id, patch, now_ms() as f64)
                && let Err(reason) = next_vault.store(self.data_dir())
            {
                return Answer::NotPorted(reason);
            }
        }
        settle_in_store(
            &mut store,
            bot_id,
            &thread_id,
            message_id,
            "done",
            Some(&login.site),
            None,
        )
    }
}
