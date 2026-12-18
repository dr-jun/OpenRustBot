//! Glue from the front door to `openrustbot-server`, the Rust-owned store and turn runtime
//! (Slice 2 writes and Slice 3; `F06`, `F07`, `F08`, `F12`, `F45` of the unified table):
//!
//! - `GET /api/bots`, `GET /api/bots/{id}`, `POST /api/bots`, `PATCH` and `DELETE /api/bots/{id}`
//! - `POST /api/bots/{id}/tasks`, `.../tasks/{thread}/forks`, `.../tasks/delete`,
//!   `POST`, `PATCH` and `DELETE /api/bots/{id}/tasks/{thread}`
//! - `POST /api/bots/{id}/messages`, `POST /api/bots/{id}/interrupt`
//! - `GET /api/events`, `GET /api/notifications`, `POST /api/notifications/read-all`,
//!   `POST /api/notifications/{id}/read`
//!
//! While Rust owns the data directory (`crate::owned`, ADR-011) these are answered here for the
//! owner of the place (`crate::owner`). Nothing else can answer them then: the original's directory
//! is another one. So a request that is not the owner's, or that asks for something not ported, is
//! refused with `501` and its reason, and only a path the original's own patterns do not match goes
//! to the original. While the original owns the directory every one of these goes to it.
//!
//! `RUST_ANYTHING_UNIT_OPENRUSTBOT_SERVER=original` keeps the original the owner (`crate::owned`).

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use openrustbot_server::audit;
use openrustbot_server::routes::{Answer, Incoming, route_body_limit};
use openrustbot_server::visibility::Viewer;

use crate::auth::{self, GateOutcome, viewer_for_personal_auth};
use crate::original::{MAX_PROXY_BODY_BYTES, Original, peer_of};
use crate::owned;

/// Bounded amount of excess request body bytes drained (without retaining in memory) once a route's
/// body limit is crossed, so HTTP/1.1 clients read the `413` response cleanly instead of ECONNRESET.
const DRAIN_SLACK_BYTES: usize = 8 * 1024 * 1024;

enum CappedBody {
    Bytes(Bytes),
    TooLarge,
}

fn parse_valid_content_length(headers: &axum::http::HeaderMap) -> Option<u64> {
    let mut values = headers.get_all(header::CONTENT_LENGTH).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let raw = first.to_str().ok()?.trim();
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok()
}

async fn read_body_capped(
    body: Body,
    limit: usize,
    declared_length: Option<u64>,
) -> Option<CappedBody> {
    let mut exceeded = declared_length.is_some_and(|len| len > limit as u64);
    let mut buf: Vec<u8> = Vec::new();
    let mut drained: usize = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.ok()?;
        if exceeded {
            drained = drained.saturating_add(chunk.len());
            if drained >= DRAIN_SLACK_BYTES {
                break;
            }
            continue;
        }
        if buf.len().saturating_add(chunk.len()) > limit {
            exceeded = true;
            buf = Vec::new();
            drained = chunk.len();
            if drained >= DRAIN_SLACK_BYTES {
                break;
            }
            continue;
        }
        buf.extend_from_slice(&chunk);
    }
    if exceeded {
        Some(CappedBody::TooLarge)
    } else {
        Some(CappedBody::Bytes(Bytes::from(buf)))
    }
}

/// `json(res, status, body)` of the original: `content-type: application/json`, optional
/// `set-cookie` re-issue for cookie sessions, and a body sent in chunks, so no `Content-Length`.
fn json_response(status: u16, body: String, set_cookie: Option<&str>) -> Response {
    let chunks =
        futures_util::stream::once(
            async move { Ok::<_, std::convert::Infallible>(Bytes::from(body)) },
        );
    let mut builder = Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(cookie) = set_cookie
        && let Ok(value) = HeaderValue::from_str(cookie)
    {
        builder = builder.header(header::SET_COOKIE, value);
    }
    builder
        .body(Body::from_stream(chunks))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn to_original(original: &Original, parts: Parts, body: Bytes) -> Response {
    let target = parts
        .uri
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_string();
    let peer = peer_of(&parts);
    original
        .answer(parts.method, &target, &parts.headers, body, peer)
        .await
}

/// Routes opened for paired personal-server sessions, read from the single route table
/// (`openrustbot_server::routes::ROUTE_GROUPS`). Every route with `paired_allowed: false` stays on
/// the `501` policy so ownership is never expanded implicitly.
fn paired_session_route_allowed(route: &str) -> bool {
    openrustbot_server::routes::route_paired_allowed(route)
}

fn is_route_id(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// `companionDevice(req)`'s device (`server/routes/live.ts:63-67`): one `x-openmausbot-companion-device`
/// value matching `^[\w-]{1,128}$`. Node joins repeated values with ", ", which never matches.
fn companion_device_header(headers: &axum::http::HeaderMap) -> Option<String> {
    let mut values = headers.get_all("x-openmausbot-companion-device").iter();
    let first = values.next()?;
    let device = first.as_bytes();
    (values.next().is_none()
        && (1..=128).contains(&device.len())
        && device
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-'))
    .then(|| String::from_utf8_lossy(device).into_owned())
}

/// Exact Node header equality for `x-openmausbot-companion === "1"` (repeated headers fold with
/// `", "` so two `"1"` headers never equal `"1"`).
fn is_companion_header(headers: &axum::http::HeaderMap) -> bool {
    let mut values = headers.get_all("x-openmausbot-companion").iter();
    let Some(first) = values.next() else {
        return false;
    };
    values.next().is_none() && first.as_bytes() == b"1"
}

#[derive(Debug, Clone, Copy)]
enum BotAuditPlan<'a> {
    Create,
    Update(&'a str),
    Delete(&'a str),
}

/// Subset of `adminAuditPlan` (`server/admin-audit-plan.ts:20-31`) handled by `openrustbot_server`.
fn bot_audit_plan<'a>(method: &Method, normalized_path: &'a str) -> Option<BotAuditPlan<'a>> {
    if *method == Method::POST
        && matches!(
            normalized_path,
            "/api/bots" | "/api/teams/import" | "/api/share/import" | "/api/org-library/add"
        )
    {
        return Some(BotAuditPlan::Create);
    }
    let rest = normalized_path.strip_prefix("/api/bots/")?;
    let mut parts = rest.split('/');
    let id = parts.next()?;
    if !is_route_id(id) {
        return None;
    }
    match (parts.next(), parts.next()) {
        (None, _) => {
            if *method == Method::PATCH {
                Some(BotAuditPlan::Update(id))
            } else if *method == Method::DELETE {
                Some(BotAuditPlan::Delete(id))
            } else {
                None
            }
        }
        (Some("profile"), None) if *method == Method::PATCH => Some(BotAuditPlan::Update(id)),
        (Some("always-allow"), None) if *method == Method::POST => Some(BotAuditPlan::Update(id)),
        _ => None,
    }
}

/// What a webhook request changes, for the admin activity log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WebhookAuditPlan<'a> {
    Create,
    Change { id: &'a str, rotate: bool },
}

/// The webhook part of `adminAuditPlan` (`server/admin-audit-plan.ts:24, 31-32`):
/// `POST /api/webhooks`, `PATCH|DELETE /api/webhooks/{id}`, `POST /api/webhooks/{id}/rotate`.
fn webhook_audit_plan<'a>(
    method: &Method,
    normalized_path: &'a str,
) -> Option<WebhookAuditPlan<'a>> {
    if *method == Method::POST && normalized_path == "/api/webhooks" {
        return Some(WebhookAuditPlan::Create);
    }
    let rest = normalized_path.strip_prefix("/api/webhooks/")?;
    let (id, rotate) = match rest.strip_suffix("/rotate") {
        Some(id) => (id, true),
        None => (rest, false),
    };
    let named = if rotate {
        *method == Method::POST
    } else {
        *method == Method::PATCH || *method == Method::DELETE
    };
    (named && is_route_id(id)).then_some(WebhookAuditPlan::Change { id, rotate })
}

/// `route` is the route as wired (`GET /api/bots/{id}`); `normalized_path` and `normalized_query`
/// come from `auth_rs::parse_request_url` matching `new URL(req.url, base)` of `server/index.ts`.
pub async fn handle(
    route: &str,
    normalized_path: &str,
    normalized_query: &str,
    req: Request,
) -> Response {
    let Some(original) = Original::current() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "front door: the server is still starting",
        )
            .into_response();
    };
    let (parts, body) = req.into_parts();
    let Some(app) = owned::app() else {
        let Ok(body) = axum::body::to_bytes(body, MAX_PROXY_BODY_BYTES).await else {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "front door: request body exceeds proxy limit",
            )
                .into_response();
        };
        return to_original(original, parts, body).await;
    };
    let peer = peer_of(&parts);
    // Security invariant: authenticate and authorize BEFORE buffering any request body bytes.
    let (
        request_auth,
        viewer,
        is_admin,
        reissued_cookie,
        is_paired_session,
        actor_key,
        sender,
        session_id,
        session_live,
    ) = if let Some(outcome) = auth::gate(&parts, peer) {
        match outcome {
            GateOutcome::Refused(response) => return response,
            GateOutcome::Allowed {
                auth: auth @ auth_rs::RequestAuth::Session { .. },
                reissued_cookie,
            } => {
                if !paired_session_route_allowed(route) {
                    return owned::not_ported(&format!("{route} for a paired session (A4b)"));
                }
                let sid = match &auth {
                    auth_rs::RequestAuth::Session { session, .. } => session.id.clone(),
                    _ => unreachable!(),
                };
                let sid_for_live = sid.clone();
                let live: std::sync::Arc<dyn Fn() -> bool + Send + Sync> =
                    std::sync::Arc::new(move || {
                        owned::auth().is_some_and(|auth| auth.is_session_live(&sid_for_live))
                    });
                let viewer = viewer_for_personal_auth(&auth);
                let is_admin = auth_rs::owner_or_admin(&auth);
                let actor_key = auth_rs::actor_key(&auth);
                let sender = owned::auth().and_then(|state| state.message_sender(&auth));
                (
                    Some(auth),
                    viewer,
                    is_admin,
                    reissued_cookie,
                    true,
                    actor_key,
                    sender,
                    Some(sid),
                    Some(live),
                )
            }
            GateOutcome::Allowed {
                auth: auth @ auth_rs::RequestAuth::Loopback { .. },
                reissued_cookie,
            } => {
                let is_admin = auth_rs::owner_or_admin(&auth);
                (
                    Some(auth),
                    Viewer::All,
                    is_admin,
                    reissued_cookie,
                    false,
                    None,
                    None,
                    None,
                    None,
                )
            }
        }
    } else {
        (None, Viewer::All, true, None, false, None, None, None, None)
    };
    // A Live settings save is a config save, which the original records in the admin activity log
    // while someone else has access here (`onConfigSaved`, `server/index.ts:1225-1230`).
    if route == "PATCH /api/live/settings"
        && owned::auth().is_some_and(|state| state.has_chat_only_access())
    {
        return owned::not_ported(&format!("{route} while admin activity is recorded"));
    }
    let limit = route_body_limit(route);
    let declared_length = parse_valid_content_length(&parts.headers);
    let (body, body_too_large) = match read_body_capped(body, limit, declared_length).await {
        Some(CappedBody::Bytes(bytes)) => (bytes, false),
        Some(CappedBody::TooLarge) => (Bytes::new(), true),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                "front door: unreadable request body",
            )
                .into_response();
        }
    };
    let audit_plan = bot_audit_plan(&parts.method, normalized_path);
    let hook_plan = webhook_audit_plan(&parts.method, normalized_path);
    let config_plan = matches!(route, "PUT /api/config" | "PATCH /api/config");
    let audit_auth = owned::auth();
    let shared_at_start = if audit_plan.is_some() || hook_plan.is_some() || config_plan {
        audit_auth
            .as_ref()
            .is_some_and(|state| state.has_chat_only_access())
    } else {
        false
    };
    let config_before = config_plan.then(|| app.read_config_json_snapshot());
    let audit_before = match audit_plan {
        Some(BotAuditPlan::Update(id) | BotAuditPlan::Delete(id)) => app.audit_bot_snapshot(id),
        _ => None,
    };
    let hook_before = match hook_plan {
        Some(WebhookAuditPlan::Change { id, .. }) => app.audit_webhook(id),
        _ => None,
    };
    let auth_req = crate::owner::to_auth_request(&parts.method, &parts.headers, peer);
    let authorization = auth_req.headers.first("authorization").map(str::to_owned);
    let content_type = auth_req.headers.first("content-type").map(str::to_owned);
    let content_length = auth_req.headers.first("content-length").map(str::to_owned);
    let range = auth_req.headers.first("range").map(str::to_owned);
    let if_none_match = auth_req.headers.first("if-none-match").map(str::to_owned);
    let has_origin = auth_req
        .headers
        .first("origin")
        .is_some_and(|s| !s.trim().is_empty());
    let is_same_origin = auth_rs::is_same_origin(&auth_req);
    let is_service = matches!(
        &request_auth,
        Some(auth_rs::RequestAuth::Loopback {
            trust: Some(auth_rs::LoopbackTrust::Service),
            ..
        })
    );
    let computer_secret = auth_req
        .headers
        .first("x-omb-computer-secret")
        .map(str::to_owned);
    let companion_device = match &request_auth {
        Some(auth_rs::RequestAuth::Loopback {
            companion_device, ..
        }) => companion_device.clone(),
        _ => None,
    };
    let answer = app
        .handle(Incoming {
            method: parts.method.as_str(),
            path: normalized_path,
            query: normalized_query,
            last_event_id: openmausbot_runtime::hub::last_event_id(&parts.headers),
            viewer,
            is_admin,
            is_paired_session,
            companion: is_companion_header(&parts.headers),
            actor_key,
            sender,
            session_id,
            session_live,
            authorization,
            content_type,
            content_length,
            range,
            computer_secret,
            if_none_match,
            companion_device,
            has_origin,
            is_same_origin,
            is_service,
            companion_device_header: companion_device_header(&parts.headers),
            body: &body,
            body_too_large,
        })
        .await;
    if let Answer::Json(status, ref response_body) = answer
        && status < 400
        && let (Some(auth_state), Some(auth), Some(plan)) =
            (audit_auth, request_auth.as_ref(), audit_plan)
        && (shared_at_start || auth_state.has_chat_only_access())
    {
        record_bot_audit(
            app,
            auth_state,
            auth,
            &parts,
            peer,
            plan,
            audit_before,
            &body,
            response_body,
        );
    }
    if let Answer::Json(status, ref response_body) = answer
        && status < 400
        && let (Some(auth_state), Some(auth), Some(plan)) =
            (audit_auth, request_auth.as_ref(), hook_plan)
        && (shared_at_start || auth_state.has_chat_only_access())
    {
        record_webhook_audit(
            app,
            auth_state,
            auth,
            &parts,
            peer,
            plan,
            hook_before.as_ref(),
            &body,
            response_body,
        );
    }
    if let Answer::Json(status, _) = answer
        && status < 400
        && !app.desktop_managed
        && let (Some(auth_state), Some(auth), Some(before)) =
            (audit_auth, request_auth.as_ref(), config_before.as_ref())
    {
        let after = app.read_config_json_snapshot();
        if shared_at_start
            || auth_state.has_chat_only_access()
            || audit::shared_sign_in_config(before)
            || audit::shared_sign_in_config(&after)
        {
            let rows = audit::config_change_rows(before, &after);
            if !rows.is_empty() {
                let actor = auth::admin_actor_for(auth, &parts, peer);
                for row in rows {
                    auth_state.append_admin_action_row(row, actor.clone());
                }
            }
        }
    }
    match answer {
        Answer::Json(status, body) => json_response(status, body, reissued_cookie.as_deref()),
        Answer::Bytes {
            status,
            headers,
            body,
        } => {
            let no_body_response = status == 304 || parts.method == Method::HEAD;
            let has_content_length = headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
            let mut builder = Response::builder()
                .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR));
            for (name, val) in headers {
                if !no_body_response && name.eq_ignore_ascii_case("content-length") {
                    continue;
                }
                if let (Ok(hname), Ok(hval)) = (
                    header::HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(&val),
                ) {
                    builder = builder.header(hname, hval);
                }
            }
            if let Some(cookie) = reissued_cookie.as_deref()
                && let Ok(value) = HeaderValue::from_str(cookie)
            {
                builder = builder.header(header::SET_COOKIE, value);
            }
            let response_body = if no_body_response {
                Body::empty()
            } else if has_content_length {
                Body::from(body)
            } else if body.is_empty() {
                Body::from_stream(futures_util::stream::empty::<
                    Result<Bytes, std::convert::Infallible>,
                >())
            } else {
                let chunks = futures_util::stream::once(async move {
                    Ok::<_, std::convert::Infallible>(Bytes::from(body))
                });
                Body::from_stream(chunks)
            };
            builder
                .body(response_body)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Answer::Empty(status, extra_header) => {
            let mut builder = Response::builder()
                .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR));
            if let Some((name, val)) = extra_header {
                builder = builder.header(name, val);
            }
            if let Some(cookie) = reissued_cookie.as_deref()
                && let Ok(value) = HeaderValue::from_str(cookie)
            {
                builder = builder.header(header::SET_COOKIE, value);
            }
            builder
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Answer::Events(stream) => {
            let mut response = openmausbot_runtime::hub::response(stream);
            if let Some(cookie) = reissued_cookie.as_deref()
                && let Ok(value) = HeaderValue::from_str(cookie)
            {
                response.headers_mut().insert(header::SET_COOKIE, value);
            }
            response
        }
        Answer::NotPorted(reason) => owned::not_ported(&reason),
        // A path the original's own route patterns do not match (e.g. non-`[\w-]+` bot id):
        // loopback proxies to the original, while paired sessions remain `501` rather than
        // leaking to the unshared fallback original (matching `original::proxy`).
        Answer::Pass if is_paired_session => owned::not_ported(&format!(
            "{} {} for a paired session (A4b)",
            parts.method, normalized_path
        )),
        Answer::Pass => to_original(original, parts, body).await,
    }
}

/// Handles unmapped HTTP methods and malformed dynamic IDs on path shapes whose routes are all
/// owned by Rust (`server/index.ts:12528-12584, 15054`).
///
/// Runs the exact original gate pipeline with ZERO request body buffering:
/// 1. `auth::gate` (`401`/`403` and sliding `Set-Cookie` re-issue for cookie sessions)
/// 2. Gate-level subject visibility (`404 no such bot/conversation/attachment`)
/// 3. Move-freeze front-of-table guard (`410 home_moved` / `409 moved`)
/// 4. `404 {"error":"no route: <METHOD> <path>"}`
pub async fn handle_owned_no_route(normalized_path: &str, req: Request) -> Response {
    let Some(original) = Original::current() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "front door: the server is still starting",
        )
            .into_response();
    };
    let (parts, body) = req.into_parts();
    let Some(app) = owned::app() else {
        let Ok(body) = axum::body::to_bytes(body, MAX_PROXY_BODY_BYTES).await else {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "front door: request body exceeds proxy limit",
            )
                .into_response();
        };
        return to_original(original, parts, body).await;
    };
    let peer = peer_of(&parts);
    let (request_auth, viewer, reissued_cookie) = if let Some(outcome) = auth::gate(&parts, peer) {
        match outcome {
            GateOutcome::Refused(response) => return response,
            GateOutcome::Allowed {
                auth,
                reissued_cookie,
            } => {
                let viewer = viewer_for_personal_auth(&auth);
                (Some(auth), viewer, reissued_cookie)
            }
        }
    } else {
        (None, Viewer::All, None)
    };
    if let Some(Answer::Json(status, response_body)) =
        app.check_subject_hidden(normalized_path, &viewer)
    {
        return json_response(status, response_body, reissued_cookie.as_deref());
    }
    if let Some(auth) = request_auth.as_ref()
        && let Some(frozen) = owned::check_move_freeze_response(
            auth,
            parts.method.as_str(),
            normalized_path,
            reissued_cookie.as_deref(),
        )
    {
        return frozen;
    }
    let body = serde_json::json!({
        "error": format!("no route: {} {}", parts.method.as_str(), normalized_path)
    })
    .to_string();
    json_response(404, body, reissued_cookie.as_deref())
}

#[allow(clippy::too_many_arguments)]
fn record_bot_audit(
    app: &openrustbot_server::turn::App,
    auth_state: &auth::OwnedAuth,
    request_auth: &auth_rs::RequestAuth,
    parts: &Parts,
    peer: Option<std::net::SocketAddr>,
    plan: BotAuditPlan<'_>,
    audit_before: Option<audit::BotAuditBefore>,
    request_body: &[u8],
    response_body: &str,
) {
    let rows = match plan {
        BotAuditPlan::Create => serde_json::from_str::<serde_json::Value>(response_body)
            .ok()
            .map(|reply| {
                let id_of = |value: &serde_json::Value| {
                    value
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                };
                let mut seen = std::collections::HashSet::new();
                let mut ids = Vec::new();
                if let Some(id) = reply.get("bot").and_then(id_of)
                    && seen.insert(id.clone())
                {
                    ids.push(id);
                }
                if let Some(bots) = reply.get("bots").and_then(serde_json::Value::as_array) {
                    for bot in bots {
                        if let Some(id) = id_of(bot)
                            && seen.insert(id.clone())
                        {
                            ids.push(id);
                        }
                    }
                }
                ids.into_iter()
                    .filter_map(|created_id| {
                        app.audit_bot_snapshot(&created_id).map(|after| {
                            let name = after.name.unwrap_or_default();
                            audit::bot_create_row(&created_id, &name, after.snapshot)
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        BotAuditPlan::Update(id) => match audit_before {
            Some(before) if !before.is_person_default => {
                let parsed_req = if request_body.is_empty() {
                    serde_json::json!({})
                } else {
                    serde_json::from_slice::<serde_json::Value>(request_body)
                        .unwrap_or(serde_json::Value::Null)
                };
                let requested = audit::requested_bot_fields(&parsed_req);
                match app.audit_bot_snapshot(id) {
                    Some(after) => audit::bot_change_rows(
                        id,
                        after.name.as_deref(),
                        &before.snapshot,
                        &after.snapshot,
                        &requested,
                    ),
                    None => Vec::new(),
                }
            }
            _ => Vec::new(),
        },
        BotAuditPlan::Delete(id) => match audit_before {
            Some(before) if !before.is_person_default && app.audit_bot_snapshot(id).is_none() => {
                vec![audit::bot_delete_row(
                    id,
                    before.name.as_deref(),
                    before.snapshot,
                )]
            }
            _ => Vec::new(),
        },
    };
    if rows.is_empty() {
        return;
    }
    let actor = auth::admin_actor_for(request_auth, parts, peer);
    for row in rows {
        auth_state.append_admin_action_row(row, actor.clone());
    }
}

/// The webhook rows of `adminAuditRows` (`server/index.ts:1300-1317`).
#[allow(clippy::too_many_arguments)]
fn record_webhook_audit(
    app: &openrustbot_server::turn::App,
    auth_state: &auth::OwnedAuth,
    request_auth: &auth_rs::RequestAuth,
    parts: &Parts,
    peer: Option<std::net::SocketAddr>,
    plan: WebhookAuditPlan<'_>,
    before: Option<&serde_json::Map<String, serde_json::Value>>,
    request_body: &[u8],
    response_body: &str,
) {
    let rows = match plan {
        WebhookAuditPlan::Create => serde_json::from_str::<serde_json::Value>(response_body)
            .ok()
            .and_then(|reply| {
                reply
                    .get("webhook")
                    .and_then(|hook| hook.get("id"))
                    .and_then(serde_json::Value::as_str)
                    .and_then(|id| app.audit_webhook(id))
            })
            .map(|created| {
                audit::webhook_rows(Some(&created), None, None, false, &serde_json::Value::Null)
            })
            .unwrap_or_default(),
        WebhookAuditPlan::Change { id, rotate } => {
            let Some(before) = before else {
                return;
            };
            // `parsedBodyOf(req)`: the body the route read.
            let parsed = if request_body.is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_slice::<serde_json::Value>(request_body)
                    .unwrap_or(serde_json::Value::Null)
            };
            let after = app.audit_webhook(id);
            audit::webhook_rows(None, Some(before), after.as_ref(), rotate, &parsed)
        }
    };
    if rows.is_empty() {
        return;
    }
    let actor = auth::admin_actor_for(request_auth, parts, peer);
    for row in rows {
        auth_state.append_admin_action_row(row, actor.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use auth_rs::{
        AuthVia, Exchange, ExchangeResult, LoopbackTrust, OpenPairing, Options, RequestAuth, Scope,
        SessionRegistry,
    };

    #[test]
    fn viewer_mapping_matches_personal_server_visibility_contract() {
        let dir = std::env::temp_dir().join(format!(
            "orb-server-viewer-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sessions.json").to_string_lossy().into_owned();
        let mut reg = SessionRegistry::open(Options::new(file)).unwrap();

        let loopback = RequestAuth::Loopback {
            scopes: vec![Scope::Admin, Scope::Client],
            trust: Some(LoopbackTrust::Owner),
            companion_device: None,
        };
        assert_eq!(viewer_for_personal_auth(&loopback), Viewer::All);

        let p_admin = reg
            .open_pairing(OpenPairing {
                scopes: Some(vec![Scope::Admin, Scope::Client]),
                ..Default::default()
            })
            .unwrap();
        let admin_token = match reg
            .exchange(&Exchange {
                code: p_admin.code,
                label: "Admin".to_owned(),
                source: "127.0.0.1".to_owned(),
                ..Default::default()
            })
            .unwrap()
        {
            ExchangeResult::Opened { token, .. } => token,
            _ => panic!("expected opened admin session"),
        };
        let admin_rec = reg.authenticate(Some(&admin_token)).unwrap().unwrap();
        let admin_auth = RequestAuth::Session {
            scopes: admin_rec.scopes.clone(),
            session: Box::new(admin_rec),
            via: AuthVia::Bearer,
        };
        assert_eq!(viewer_for_personal_auth(&admin_auth), Viewer::All);

        let p_client = reg
            .open_pairing(OpenPairing {
                scopes: Some(vec![Scope::Client]),
                ..Default::default()
            })
            .unwrap();
        let client_token = match reg
            .exchange(&Exchange {
                code: p_client.code,
                label: "Client".to_owned(),
                source: "127.0.0.1".to_owned(),
                ..Default::default()
            })
            .unwrap()
        {
            ExchangeResult::Opened { token, .. } => token,
            _ => panic!("expected opened client session"),
        };
        let mut client_rec = reg.authenticate(Some(&client_token)).unwrap().unwrap();
        let client_anon = RequestAuth::Session {
            scopes: client_rec.scopes.clone(),
            session: Box::new(client_rec.clone()),
            via: AuthVia::Cookie,
        };
        assert_eq!(
            viewer_for_personal_auth(&client_anon),
            Viewer::Member { email: None }
        );

        client_rec.email = Some(String::new());
        let client_empty_email = RequestAuth::Session {
            scopes: client_rec.scopes.clone(),
            session: Box::new(client_rec.clone()),
            via: AuthVia::Bearer,
        };
        assert_eq!(
            viewer_for_personal_auth(&client_empty_email),
            Viewer::Member { email: None }
        );

        client_rec.email = Some("alice@example.test".to_owned());
        let client_email = RequestAuth::Session {
            scopes: client_rec.scopes.clone(),
            session: Box::new(client_rec),
            via: AuthVia::Bearer,
        };
        assert_eq!(
            viewer_for_personal_auth(&client_email),
            Viewer::Member {
                email: Some("alice@example.test".to_owned()),
            }
        );

        let _ = reg.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_response_attaches_reissued_cookie_on_success_and_error() {
        let ok = json_response(200, "{}".to_owned(), Some("omb_session=tok; Path=/"));
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(
            ok.headers().get(header::SET_COOKIE).unwrap(),
            "omb_session=tok; Path=/"
        );

        let bad = json_response(
            400,
            r#"{"error":"bad"}"#.to_owned(),
            Some("omb_session=tok; Path=/"),
        );
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            bad.headers().get(header::SET_COOKIE).unwrap(),
            "omb_session=tok; Path=/"
        );

        let missing = json_response(
            404,
            r#"{"error":"no such bot"}"#.to_owned(),
            Some("omb_session=tok; Path=/"),
        );
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            missing.headers().get(header::SET_COOKIE).unwrap(),
            "omb_session=tok; Path=/"
        );

        let no_cookie = json_response(200, "{}".to_owned(), None);
        assert!(no_cookie.headers().get(header::SET_COOKIE).is_none());
    }

    #[test]
    fn paired_session_allowlist_opens_only_ported_paired_routes() {
        assert!(paired_session_route_allowed("GET /api/bots"));
        assert!(paired_session_route_allowed("GET /api/bots/{id}"));
        assert!(paired_session_route_allowed("POST /api/bots"));
        assert!(paired_session_route_allowed("PATCH /api/bots/{id}"));
        assert!(paired_session_route_allowed("DELETE /api/bots/{id}"));
        assert!(paired_session_route_allowed("POST /api/bots/{id}/tasks"));
        assert!(paired_session_route_allowed(
            "POST /api/bots/{id}/tasks/{thread}"
        ));
        assert!(paired_session_route_allowed(
            "PATCH /api/bots/{id}/tasks/{thread}"
        ));
        assert!(paired_session_route_allowed(
            "DELETE /api/bots/{id}/tasks/{thread}"
        ));
        assert!(paired_session_route_allowed(
            "POST /api/bots/{id}/tasks/delete"
        ));
        assert!(paired_session_route_allowed(
            "POST /api/bots/{id}/tasks/{thread}/forks"
        ));
        assert!(paired_session_route_allowed("POST /api/bots/{id}/messages"));
        assert!(paired_session_route_allowed(
            "POST /api/bots/{id}/interrupt"
        ));
        assert!(paired_session_route_allowed("POST /api/bots/{id}/respond"));
        assert!(paired_session_route_allowed(
            "POST /api/threads/{id}/respond"
        ));
        assert!(paired_session_route_allowed("GET /api/notifications"));
        assert!(paired_session_route_allowed("GET /api/events"));
        assert!(paired_session_route_allowed(
            "POST /api/notifications/read-all"
        ));
        assert!(paired_session_route_allowed(
            "POST /api/notifications/{id}/read"
        ));
        assert!(paired_session_route_allowed("PUT /api/bots/order"));
        assert!(paired_session_route_allowed("PATCH /api/bots/{id}/profile"));
        assert!(paired_session_route_allowed("POST /api/bots/{id}/read"));
        assert!(paired_session_route_allowed(
            "POST /api/bots/{id}/always-allow"
        ));
        for blocked in [
            "POST /api/bots/{id}/messages/guarded",
            "POST /api/bots/{id}/queue/{qid}/steer",
            "GET /api/health",
            "PATCH /api/bots/{id}/model",
        ] {
            assert!(!paired_session_route_allowed(blocked), "{blocked}");
        }
    }

    #[test]
    fn webhook_audit_plan_matches_the_original_pattern() {
        assert_eq!(
            webhook_audit_plan(&Method::POST, "/api/webhooks"),
            Some(WebhookAuditPlan::Create)
        );
        assert_eq!(
            webhook_audit_plan(&Method::PATCH, "/api/webhooks/w-1"),
            Some(WebhookAuditPlan::Change {
                id: "w-1",
                rotate: false
            })
        );
        assert_eq!(
            webhook_audit_plan(&Method::DELETE, "/api/webhooks/rotate"),
            Some(WebhookAuditPlan::Change {
                id: "rotate",
                rotate: false
            })
        );
        assert_eq!(
            webhook_audit_plan(&Method::POST, "/api/webhooks/w_1/rotate"),
            Some(WebhookAuditPlan::Change {
                id: "w_1",
                rotate: true
            })
        );
        for (method, path) in [
            (Method::GET, "/api/webhooks"),
            (Method::POST, "/api/webhooks/w1"),
            (Method::PATCH, "/api/webhooks/w1/rotate"),
            (Method::POST, "/api/webhooks/w1/test"),
            (Method::DELETE, "/api/webhooks/a.b"),
            (Method::PATCH, "/api/webhooks/"),
        ] {
            assert!(
                webhook_audit_plan(&method, path).is_none(),
                "{method} {path}"
            );
        }
    }

    #[test]
    fn bot_audit_plan_matches_only_bot_write_routes_with_valid_ids() {
        assert!(matches!(
            bot_audit_plan(&Method::POST, "/api/bots"),
            Some(BotAuditPlan::Create)
        ));
        assert!(matches!(
            bot_audit_plan(&Method::PATCH, "/api/bots/bot_1-a"),
            Some(BotAuditPlan::Update("bot_1-a"))
        ));
        assert!(matches!(
            bot_audit_plan(&Method::PATCH, "/api/bots/bot_1-a/profile"),
            Some(BotAuditPlan::Update("bot_1-a"))
        ));
        assert!(matches!(
            bot_audit_plan(&Method::POST, "/api/bots/bot_1-a/always-allow"),
            Some(BotAuditPlan::Update("bot_1-a"))
        ));
        assert!(matches!(
            bot_audit_plan(&Method::DELETE, "/api/bots/bot_1-a"),
            Some(BotAuditPlan::Delete("bot_1-a"))
        ));
        for (method, path) in [
            (Method::GET, "/api/bots"),
            (Method::GET, "/api/bots/bot_1"),
            (Method::PATCH, "/api/bots/bad.id"),
            (Method::DELETE, "/api/bots/bad.id"),
            (Method::POST, "/api/bots/bot_1/tasks"),
            (Method::PATCH, "/api/bots/bot_1/tasks/t1"),
            (Method::DELETE, "/api/bots/bot_1/tasks/t1"),
            (Method::POST, "/api/bots/bot_1/tasks/delete"),
            (Method::POST, "/api/bots/bot_1/tasks/t1/forks"),
            (Method::POST, "/api/bots/bot_1/messages"),
        ] {
            assert!(bot_audit_plan(&method, path).is_none(), "{method} {path}");
        }
    }

    #[tokio::test]
    async fn read_body_capped_enforces_exact_limit_without_unbounded_buffering() {
        let exact = read_body_capped(Body::from(vec![b'a'; 16]), 16, Some(16))
            .await
            .expect("ok");
        match exact {
            CappedBody::Bytes(bytes) => assert_eq!(bytes.len(), 16),
            CappedBody::TooLarge => panic!("exact limit must not fail"),
        }

        let over_declared = read_body_capped(Body::from(vec![b'a'; 17]), 16, Some(17))
            .await
            .expect("ok");
        assert!(matches!(over_declared, CappedBody::TooLarge));

        let over_chunked = read_body_capped(Body::from(vec![b'a'; 17]), 16, None)
            .await
            .expect("ok");
        assert!(matches!(over_chunked, CappedBody::TooLarge));
    }
}
