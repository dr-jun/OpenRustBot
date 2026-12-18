//! The HTTP routes the Rust-owned store answers, organized by domain around one declarative route
//! table (`table::ROUTE_GROUPS`):
//!
//! - `internal`: `/api/internal/*` capability-authenticated routes (`server/index.ts`)
//! - `bots`: `GET/POST /api/bots`, `GET/PATCH/DELETE /api/bots/{id}` (`threads.ts`,
//!   `bots-create.ts`, `bot-patch.ts`, `bot-lifecycle.ts`)
//! - `tasks`: `/api/bots/{id}/tasks*` (`tasks.ts`, `threads.ts`)
//! - `bot_messages`: `POST /api/bots/{id}/{messages,interrupt,respond}`,
//!   `POST /api/threads/{id}/respond` (`bot-messages.ts`, `threads.ts`)
//! - `bot_memory`: `/api/bots/{id}/memory*`, `/api/profile/learned*` (`bot-memory.ts`, K160)
//! - `bot_skills`: `/api/bots/{id}/skill*`, `/api/skills-library*` (`bot-skills.ts`, K160)
//! - `notifications`: `GET /api/events`, `GET /api/notifications`,
//!   `POST /api/notifications/{read-all,{id}/read}` (`notifications.ts`, `server/index.ts`)
//! - `webhooks`, `app_triggers`, `check_backs`: `/api/webhooks*`, `/api/app-triggers*`,
//!   `POST /api/check-backs/{id}/cancel` (`webhooks.ts`, `app-trigger-host.ts`, `check-backs.ts`, F26)
//! - `people`: `/api/me*`, `POST /api/presence/active`, `GET /api/team-map`, and the Team Cloud's people,
//!   access and sharing routes as a personal server answers them (`me.ts`, `presence.ts`,
//!   `team-owners.ts`, `bot-access.ts`, `access-requests.ts`, `conversation-share.ts`, F10)
//!
//! Each route is the original's plain path. A request that asks for something this crate has not
//! ported is answered [`Answer::NotPorted`], which says what is missing; it is never answered
//! approximately.

mod app_settings;
mod app_triggers;
mod bot_api;
pub(crate) mod bot_data;
mod bot_link;
mod bot_memory;
mod bot_messages;
mod bot_moves;
pub(crate) mod bot_settings;
mod bot_skills;
mod bots;
mod browser;
mod calendar_calls;
mod cards;
mod chat_actions;
mod check_backs;
mod computers;
mod connectors_email;
#[cfg(test)]
mod f35_replay;
mod files_threads;
mod groups;
pub(crate) mod holds;
mod inbox_today;
mod instances;
mod internal;
mod jobs;
mod live;
pub mod mcp_servers;
mod media_apps;
pub mod move_freeze;
mod notifications;
mod observability;
mod people;
pub(crate) mod phones;
mod places_elsewhere;
mod published_apps;
mod routines;
mod setup_routes;
mod share_library;
mod shared_computers;
mod sidebar_sections;
pub mod table;
mod tasks;
mod team_context;
#[cfg(test)]
mod tests;
mod themes;
mod tts;
mod undo;
mod usage;
pub mod vault_logins;
mod web_panels;
mod webhooks;
pub(crate) mod workspace_backup;

use std::sync::Arc;

use openmausbot_runtime::hub::EventStream;
use serde_json::{Value, json};

use crate::audit::{BotAuditBefore, bot_audit_snapshot, bot_has_default_person, bot_name};
use crate::js::{Obj, stringify_raw};
use crate::turn::App;
use crate::visibility::{Viewer, VisibleSet};
use crate::wire::{PageSize, page_size};

pub use table::{
    ROUTE_GROUPS, RoutePattern, RouteSpec, Seg, is_owned_path_shape, match_route, route_body_limit,
    route_paired_allowed,
};

pub(super) const NO_SUCH_BOT: &str = "no such bot";

/// Default JSON request body cap (`readBody(req, limit = 1_000_000)`, `server/harness/http.ts:38`).
pub const DEFAULT_BODY_LIMIT_BYTES: usize = 1_000_000;

/// Request body slice paired with whether the front door already detected that the stream exceeded
/// the route's body cap (without retaining attacker-controlled bytes in memory).
#[derive(Debug, Clone, Copy)]
pub(super) struct BodySlice<'a> {
    pub bytes: &'a [u8],
    pub too_large: bool,
}

impl<'a> BodySlice<'a> {
    pub(super) fn exceeds(self, limit: usize) -> bool {
        self.too_large || self.bytes.len() > limit
    }
}

pub struct Incoming<'a> {
    pub method: &'a str,
    /// The path as sent: the original matches its patterns before any decoding.
    pub path: &'a str,
    pub query: &'a str,
    pub last_event_id: Option<String>,
    pub viewer: Viewer,
    /// `ownerOrAdmin(auth)` (`server/request-auth.ts:67-69`): owner loopback or admin session.
    pub is_admin: bool,
    /// `auth.kind === "session"` (paired session vs loopback owner).
    pub is_paired_session: bool,
    /// `req.headers["x-openmausbot-companion"] === "1"`.
    pub companion: bool,
    /// `actorKey(auth)` (`server/index.ts:953-955`): `Some(personKey(session))` for paired
    /// sessions, `None` for loopback requests.
    pub actor_key: Option<String>,
    /// `messageSender(auth)` (`server/index.ts:815-819`): `Some({ name, id })` for paired
    /// sessions with a non-empty resolved name, `None` for loopback or empty-name sessions.
    pub sender: Option<Value>,
    /// Paired session id owning a stream (`GET /api/events`), when authenticated via a session.
    pub session_id: Option<String>,
    /// Periodic liveness check (`sessions.isLive(sessionId)`) for paired SSE streams.
    pub session_live: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// First `Authorization` header (Node folding rules, Latin-1 decoded) for internal capability routes.
    pub authorization: Option<String>,
    /// First `Content-Type` header.
    pub content_type: Option<String>,
    /// First `Content-Length` header.
    pub content_length: Option<String>,
    /// First `Range` header.
    pub range: Option<String>,
    /// `x-omb-computer-secret` as Node's `req.headers` gives it (duplicates joined with `", "`):
    /// the credential a desktop lends its computer with (`server/routes/shared-computers.ts`).
    pub computer_secret: Option<String>,
    /// First `If-None-Match` header (used by `GET/HEAD /api/theme-assets/{theme}/{file}`).
    pub if_none_match: Option<String>,
    /// Companion device id when authenticated via loopback companion token (`RequestAuth::Loopback`).
    pub companion_device: Option<String>,
    /// True when the request carried a non-empty `Origin` header (browser origin).
    pub has_origin: bool,
    /// `isSameOrigin(req)` (`server/request-auth.ts`): true when no `Origin` header is present or
    /// the `Origin` matches the request host/scheme (or a legacy allowed origin).
    pub is_same_origin: bool,
    /// True when loopback auth has `LoopbackTrust::Service` (worker/service trust).
    pub is_service: bool,
    /// `x-openmausbot-companion-device` when it is one value matching `^[\w-]{1,128}$` (`companionDevice`,
    /// `server/routes/live.ts:63-67`): the phone the companion names, whatever the request's own auth.
    pub companion_device_header: Option<String>,
    pub body: &'a [u8],
    /// True when the front door stopped retaining the request body because it exceeded the route's
    /// byte cap (`DEFAULT_BODY_LIMIT_BYTES`, `IMAGE_MAX_BYTES`, or `FILE_MAX_BYTES`).
    pub body_too_large: bool,
}

impl<'a> Incoming<'a> {
    pub(super) fn body_slice(&self) -> BodySlice<'a> {
        BodySlice {
            bytes: self.body,
            too_large: self.body_too_large,
        }
    }
}

pub enum Answer {
    /// A status and a JSON body, sent as the original's `json(res, status, body)` sends it.
    Json(u16, String),
    /// Arbitrary status, headers, and raw bytes (images, attachments, exports, message files).
    Bytes {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// A status with an empty body and an optional single header (e.g. `405 allow: POST`).
    Empty(u16, Option<(&'static str, &'static str)>),
    /// `GET /api/events`.
    Events(EventStream),
    /// A request of one of these routes that needs something not ported yet.
    NotPorted(String),
    /// Not one of these routes.
    Pass,
}

pub(super) fn json_answer(status: u16, body: Value) -> Answer {
    Answer::Json(status, stringify_raw(&body))
}

pub(super) fn refuse(status: u16, message: &str) -> Answer {
    json_answer(status, json!({ "error": message }))
}

pub(super) fn failed(error: String) -> Answer {
    // The original's uncaught route error: 500 with the message.
    eprintln!("[server] {error}");
    refuse(500, &error)
}

/// `[\w-]+`: an id in a route pattern.
pub(super) fn is_id(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `[a-z0-9-]+`: a skill slug in a route pattern (`bot-skills.ts:82, 173`).
pub(super) fn is_slug(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `[\w.-]+`: an attachment file name segment in a route pattern (`threads.ts:475`).
pub(super) fn is_file_name(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `url.searchParams.get(name)`: the first value.
pub(super) fn param(query: &str, name: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// `readBody(req, limit)` (`server/harness/http.ts:38-81`): refuses bodies larger than `limit`
/// with `413 {"error":"body too large"}`, treats an empty body as `{}`, and refuses invalid JSON.
pub(super) fn read_body_limited(body: BodySlice<'_>, limit: usize) -> Result<Value, Answer> {
    if body.exceeds(limit) {
        return Err(refuse(413, "body too large"));
    }
    let text = String::from_utf8_lossy(body.bytes);
    if text.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str::<Value>(&text).map_err(|error| {
        let said = error.to_string();
        // JSON.parse reads these and this parser does not: the original's answer is not known here.
        if ["surrogate", "recursion", "out of range"]
            .iter()
            .any(|cause| said.contains(cause))
        {
            Answer::NotPorted(format!(
                "a request body this port does not read as JSON.parse does ({said})"
            ))
        } else {
            refuse(400, "invalid JSON body")
        }
    })
}

/// `readBody(req)` with the default 1,000,000-byte limit.
pub(super) fn read_body(body: BodySlice<'_>) -> Result<Value, Answer> {
    read_body_limited(body, DEFAULT_BODY_LIMIT_BYTES)
}

/// A time a thread setting takes: a finite number that is not negative.
pub(super) fn is_timestamp(value: &Value) -> bool {
    value.as_f64().is_some_and(|at| at.is_finite() && at >= 0.0)
}

/// A setting of the request that is there to be acted on (`!== undefined && !== null`).
pub(super) fn asks_for(body: &Obj, key: &str) -> bool {
    body.get(key).is_some_and(|value| !value.is_null())
}

impl App {
    /// Gate-level personal-server subject visibility (`server/index.ts:12565-12568`,
    /// `server/bot-visibility.ts:348-360, 390-398`): any `/api/bots/{id}` (except `"order"`),
    /// `/api/threads/{id}`, or `/api/attachments/{name}` targeting a hidden subject returns
    /// `404` with the same error as a missing id before body parsing, move-freeze, or route
    /// matching (including unmapped methods on owned path shapes).
    pub fn check_subject_hidden(&self, path: &str, viewer: &Viewer) -> Option<Answer> {
        let rest = path.strip_prefix("/api/")?;
        let segments: Vec<&str> = rest.split('/').collect();
        if let ["bots", id, ..] = segments.as_slice()
            && is_id(id)
            && *id != "order"
            && self.bot_subject_hidden(id, viewer)
        {
            return Some(refuse(404, NO_SUCH_BOT));
        }
        if let ["threads", thread_id, ..] = segments.as_slice()
            && is_id(thread_id)
            && self.thread_subject_hidden(thread_id, viewer)
        {
            return Some(refuse(404, "no such conversation"));
        }
        if let ["attachments", name] = segments.as_slice()
            && is_file_name(name)
        {
            match self.attachment_subject_hidden(name, viewer) {
                Ok(true) => return Some(refuse(404, "no such attachment")),
                Ok(false) => {}
                Err(err) => return Some(failed(err)),
            }
        }
        None
    }

    pub async fn handle(self: &Arc<Self>, request: Incoming<'_>) -> Answer {
        let Some(rest) = request.path.strip_prefix("/api/") else {
            return Answer::Pass;
        };
        let segments: Vec<&str> = rest.split('/').collect();
        if let Some(hidden) = self.check_subject_hidden(request.path, &request.viewer) {
            return hidden;
        }
        // Move-freeze front-of-table guard (`ROUTES.unshift(createMoveFreezeRoutes(...))`,
        // `server/index.ts:9375, 12584`): companion phone `410 home_moved` and frozen-server
        // `409 moved` write refusal run before every other route including `/api/internal/*`.
        if let Some(answer) = self.check_move_freeze_gate(&request) {
            return answer;
        }
        // Nothing under `/api/internal/` may ever fall back to the original server while Rust owns
        // the data directory (`server/index.ts:12584, 12743-14348`).
        if request.path.starts_with("/api/internal/") {
            return self.handle_internal(
                request.method,
                request.path,
                request.query,
                request.authorization.as_deref(),
                request.body_slice(),
            );
        }
        let (method, path) = (request.method, request.path);
        match table::dispatch(self, request, &segments).await {
            Some(answer) => answer,
            None if table::is_owned_path_shape(method, path) => {
                refuse(404, &format!("no route: {method} {path}"))
            }
            None => Answer::Pass,
        }
    }

    /// A bot or a thread this store holds: a request about one must never be answered by anything
    /// that does not hold it.
    pub fn knows(&self, id: &str) -> bool {
        let store = self.store();
        store.bot(id).is_some() || store.bot_by_thread(id).is_some()
    }

    /// Snapshot of one bot for `beginAdminAudit` (`server/index.ts:1257-1261`).
    pub fn audit_bot_snapshot(&self, bot_id: &str) -> Option<BotAuditBefore> {
        let store = self.store();
        let bot = store.bot(bot_id)?;
        Some(BotAuditBefore {
            snapshot: bot_audit_snapshot(bot),
            name: bot_name(bot),
            is_person_default: bot_has_default_person(bot),
        })
    }

    fn bot_subject_hidden(&self, bot_id: &str, viewer: &Viewer) -> bool {
        if !matches!(viewer, Viewer::Member { .. }) {
            return false;
        }
        let store = self.store();
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        if visible.everything() {
            return false;
        }
        store.bot(bot_id).is_some_and(|bot| !visible.bot(bot))
    }

    fn thread_subject_hidden(&self, thread_id: &str, viewer: &Viewer) -> bool {
        if !matches!(viewer, Viewer::Member { .. }) {
            return false;
        }
        let store = self.store();
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        if visible.everything() {
            return false;
        }
        store
            .bot_by_thread(thread_id)
            .is_some_and(|bot| !visible.bot(bot))
    }

    fn attachment_subject_hidden(&self, name: &str, viewer: &Viewer) -> Result<bool, String> {
        if !matches!(viewer, Viewer::Member { .. }) {
            return Ok(false);
        }
        let store = self.store();
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        if visible.everything() {
            return Ok(false);
        }
        let threads = store.threads_referencing(name)?;
        Ok(!visible.attachment(name, &store.bots, &threads))
    }

    pub(super) fn page_limit(query: &str, name: &str) -> Result<Option<usize>, Answer> {
        match page_size(param(query, name).as_deref()) {
            PageSize::Bad => Err(refuse(
                400,
                &format!("{name} must be a non-negative whole number"),
            )),
            PageSize::Absent => Ok(None),
            PageSize::Size(size) => Ok(Some(size)),
        }
    }
}
