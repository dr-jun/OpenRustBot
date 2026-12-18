//! Front-door route dispatcher matching the original server's URL-normalized path and exact
//! HTTP method semantics (`server/index.ts:12407-12414`).
//!
//! Routing runs through a single fallback dispatcher rather than Axum's `MethodRouter` so that:
//! 1. Every route matches on `auth_rs::parse_request_url(req.uri, port).path()` (resolving `.` /
//!    `..` dot-segments and `//host/path` identically to `new URL(req.url, base).pathname`), while
//!    unhandled requests forward their raw target unchanged to the original.
//! 2. `HEAD` never matches `GET` handlers.
//! 3. Wrong methods never acquire a synthesized `Allow` header.

use std::collections::HashMap;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::Method;
use axum::response::Response;

use crate::auth;
use crate::original::{self, Original};
use crate::owned;

mod mention_boundary;
mod openmausbot_storage;
mod openrustbot_server;
mod pairing_code;

/// `RUST_ANYTHING_UNIT_<NAME>=original` sends that unit back to the original.
fn sent_to_original(unit: &str) -> bool {
    std::env::var(format!("RUST_ANYTHING_UNIT_{unit}")).is_ok_and(|v| v == "original")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Environment,
    DomainCheck,
    AuthPair,
    CompanionPair,
    CliLoginStart,
    CliLoginPoll,
    CliLoginList,
    CliLoginAnswer,
    EmailSignInStart,
    EmailSignInVerify,
    AuthSession,
    StreamTicket,
    Logout,
    ListPairings,
    CreatePairing,
    CancelPairing,
    ListSessions,
    RevokeSession,
    Seats,
    Health,
    Brand,
    StopLine,
    Search,
    ThreadMessages,
    Server(&'static str),
    McpOAuthCallback,
    PageFiles,
    OwnedMissing,
    Proxy,
}

fn is_route_id(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn is_hex64(segment: &str) -> bool {
    segment.len() == 64
        && segment
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Returns `true` when `segments` matches the shape of a front-door route whose methods are all
/// owned by Rust (so unmapped HTTP methods and malformed dynamic IDs answer `404 no route`
/// directly instead of falling back or returning `501`).
fn is_owned_front_door_shape(segments: &[&str]) -> bool {
    match segments {
        [""]
        | [".well-known", "openmausbot", "environment"]
        | ["api", "auth", "pair"]
        | ["api", "pair"]
        | ["api", "auth", "cli-login"]
        | ["api", "auth", "email", "start"]
        | ["api", "auth", "email", "verify"]
        | ["api", "auth", "session"]
        | ["api", "auth", "stream-ticket"]
        | ["api", "auth", "logout"]
        | ["api", "auth", "pairing"]
        | ["api", "auth", "sessions"]
        | ["api", "seats"]
        | ["api", "health"]
        | ["api", "brand"]
        | ["api", "stop-line"]
        | ["api", "search"]
        | ["api", "web-panels"] => true,
        ["api", "auth", "cli-login", id]
        | ["api", "auth", "cli-login", id, "allow" | "deny"]
        | ["api", "auth", "pairing", id]
        | ["api", "auth", "sessions", id]
        | ["api", "threads", id, "messages"]
        | ["hooks", "api", "bots", id, "messages"]
        | [".well-known", "openmausbot", "domain-check", id] => !id.is_empty(),
        _ => false,
    }
}

/// Classifies an exact HTTP method and WHATWG-URL-normalized pathname (`url.pathname`).
fn classify(method: &Method, path: &str) -> Route {
    let Some(rest) = path.strip_prefix('/') else {
        return Route::Proxy;
    };
    let segments: Vec<&str> = rest.split('/').collect();
    if ::openrustbot_server::routes::mcp_servers::is_oauth_callback(path) {
        return Route::McpOAuthCallback;
    }
    if path.starts_with("/api/page-files/") {
        return Route::PageFiles;
    }
    match (method, segments.as_slice()) {
        (&Method::GET, [".well-known", "openmausbot", "environment"]) => Route::Environment,
        (&Method::GET, [".well-known", "openmausbot", "domain-check", token])
            if is_hex64(token) =>
        {
            Route::DomainCheck
        }
        (&Method::POST, ["api", "auth", "pair"]) => Route::AuthPair,
        (&Method::POST, ["api", "pair"]) => Route::CompanionPair,
        (&Method::POST, ["api", "auth", "cli-login"]) => Route::CliLoginStart,
        (&Method::GET, ["api", "auth", "cli-login"]) => Route::CliLoginList,
        (&Method::POST, ["api", "auth", "cli-login", id]) if auth_rs::is_cli_login_id(id) => {
            Route::CliLoginPoll
        }
        (&Method::POST, ["api", "auth", "cli-login", id, action])
            if auth_rs::is_cli_login_id(id) && matches!(*action, "allow" | "deny") =>
        {
            Route::CliLoginAnswer
        }
        (&Method::POST, ["api", "auth", "email", "start"]) => Route::EmailSignInStart,
        (&Method::POST, ["api", "auth", "email", "verify"]) => Route::EmailSignInVerify,
        (&Method::GET, ["api", "auth", "session"]) => Route::AuthSession,
        (&Method::POST, ["api", "auth", "stream-ticket"]) => Route::StreamTicket,
        (&Method::POST, ["api", "auth", "logout"]) => Route::Logout,
        (&Method::GET, ["api", "auth", "pairing"]) => Route::ListPairings,
        (&Method::POST, ["api", "auth", "pairing"]) => Route::CreatePairing,
        (&Method::DELETE, ["api", "auth", "pairing", id]) if !id.is_empty() => Route::CancelPairing,
        (&Method::GET, ["api", "auth", "sessions"]) => Route::ListSessions,
        (&Method::DELETE, ["api", "auth", "sessions", id]) if !id.is_empty() => {
            Route::RevokeSession
        }
        (&Method::GET, ["api", "seats"]) => Route::Seats,
        (&Method::GET, ["api", "health"]) => Route::Health,
        (&Method::GET, ["api", "brand"]) => Route::Brand,
        (&Method::POST, ["api", "stop-line"]) => Route::StopLine,
        (&Method::GET, ["api", "search"]) => Route::Search,
        (&Method::GET, ["api", "threads", id, "messages"]) if is_route_id(id) => {
            Route::ThreadMessages
        }
        _ => {
            if let Some(spec) = ::openrustbot_server::routes::match_route(method.as_str(), path) {
                Route::Server(spec.label)
            } else if path.starts_with("/api/")
                || is_owned_front_door_shape(&segments)
                || ::openrustbot_server::routes::is_owned_path_shape(method.as_str(), path)
            {
                Route::OwnedMissing
            } else {
                Route::Proxy
            }
        }
    }
}

pub fn router() -> Router<Original> {
    Router::new().fallback(dispatch)
}

async fn dispatch(State(original): State<Original>, req: Request) -> Response {
    let raw_uri = req.uri().to_string();
    let url = match auth_rs::parse_request_url(Some(&raw_uri), owned::front_port()) {
        Ok(url) => url,
        Err(_) => {
            if owned::auth().is_some() {
                return auth::invalid_url_response();
            }
            return original::proxy(State(original), req).await;
        }
    };
    let path = url.path().to_owned();
    let query = url.query().unwrap_or_default().to_owned();
    if req.method() == Method::GET
        && !path.starts_with("/api/")
        && !path.starts_with("/.well-known/")
    {
        if let Some(app) = owned::app()
            && let Some(location) = app.move_freeze_screen(&path)
        {
            let empty_stream = futures_util::stream::empty::<
                Result<axum::body::Bytes, std::convert::Infallible>,
            >();
            return axum::response::Response::builder()
                .status(axum::http::StatusCode::FOUND)
                .header(axum::http::header::LOCATION, location)
                .header(axum::http::header::CACHE_CONTROL, "no-store")
                .body(axum::body::Body::from_stream(empty_stream))
                .unwrap_or_else(|_| {
                    axum::response::IntoResponse::into_response(
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    )
                });
        }
        if !sent_to_original("OPENRUSTBOT_SERVER")
            && let Some(auth_state) = owned::auth()
            && let Some(static_dir) = auth_state.static_dir.as_deref()
            && let Some(response) = auth::serve_static(&path, static_dir)
        {
            return response;
        }
    }
    match classify(req.method(), &path) {
        Route::Environment => auth::handle_environment(&original, req).await,
        Route::DomainCheck => {
            if sent_to_original("OPENRUSTBOT_SERVER") || owned::app().is_none() {
                return original::proxy(State(original), req).await;
            }
            let body = futures_util::stream::once(async {
                Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(
                    br#"{"error":"No active domain check."}"#,
                ))
            });
            axum::response::Response::builder()
                .status(axum::http::StatusCode::NOT_FOUND)
                .header(axum::http::header::CACHE_CONTROL, "no-store")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from_stream(body))
                .unwrap_or_else(|_| {
                    axum::response::IntoResponse::into_response(
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    )
                })
        }
        Route::AuthPair => {
            if sent_to_original("PAIRING_CODE") {
                return original::proxy(State(original), req).await;
            }
            if owned::auth().is_some() {
                return auth::handle_pair(req).await;
            }
            pairing_code::handle("POST /api/auth/pair", HashMap::new(), req).await
        }
        Route::CompanionPair => auth::handle_companion_pair(&original, req).await,
        Route::CliLoginStart => auth::handle_cli_login_start(&original, req).await,
        Route::CliLoginPoll => auth::handle_cli_login_poll(&original, &path, req).await,
        Route::CliLoginList => auth::handle_cli_login_list(&original, req).await,
        Route::CliLoginAnswer => auth::handle_cli_login_answer(&original, &path, req).await,
        Route::EmailSignInStart => {
            auth::handle_email_sign_in(&original, auth_rs::EmailSignInAction::Start, req).await
        }
        Route::EmailSignInVerify => {
            auth::handle_email_sign_in(&original, auth_rs::EmailSignInAction::Verify, req).await
        }
        Route::AuthSession => auth::handle_session(&original, req).await,
        Route::StreamTicket => auth::handle_stream_ticket(&original, req).await,
        Route::Logout => auth::handle_logout(&original, req).await,
        Route::ListPairings => auth::handle_list_pairings(&original, req).await,
        Route::CreatePairing => auth::handle_create_pairing(&original, req).await,
        Route::CancelPairing => auth::handle_cancel_pairing(&original, &path, req).await,
        Route::ListSessions => auth::handle_list_sessions(&original, req).await,
        Route::RevokeSession => auth::handle_revoke_session(&original, &path, req).await,
        Route::Seats => auth::handle_seats(&original, req).await,
        Route::Health => auth::handle_health(&original, req).await,
        Route::Brand => auth::handle_brand(&original, req).await,
        Route::StopLine => {
            if sent_to_original("MENTION_BOUNDARY") {
                return original::proxy(State(original), req).await;
            }
            mention_boundary::handle("POST /api/stop-line", HashMap::new(), req).await
        }
        Route::Search => {
            if sent_to_original("OPENMAUSBOT_STORAGE") {
                return original::proxy(State(original), req).await;
            }
            openmausbot_storage::handle("GET /api/search", &path, &query, req).await
        }
        Route::ThreadMessages => {
            if sent_to_original("OPENMAUSBOT_STORAGE") {
                return original::proxy(State(original), req).await;
            }
            openmausbot_storage::handle("GET /api/threads/{id}/messages", &path, &query, req).await
        }
        Route::Server(route) => {
            if sent_to_original("OPENRUSTBOT_SERVER") {
                return original::proxy(State(original), req).await;
            }
            openrustbot_server::handle(route, &path, &query, req).await
        }
        Route::McpOAuthCallback => {
            if sent_to_original("OPENRUSTBOT_SERVER") {
                return original::proxy(State(original), req).await;
            }
            let (status, headers, text) =
                ::openrustbot_server::routes::mcp_servers::oauth_callback_answer();
            let mut builder = axum::response::Response::builder().status(status);
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            builder
                .body(axum::body::Body::from(text))
                .unwrap_or_else(|_| {
                    axum::response::IntoResponse::into_response(
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    )
                })
        }
        Route::PageFiles => {
            if sent_to_original("OPENRUSTBOT_SERVER") || owned::app().is_none() {
                return original::proxy(State(original), req).await;
            }
            let shared = [
                ("access-control-allow-origin", "*"),
                (
                    "access-control-expose-headers",
                    "Content-Length, Content-Range, Accept-Ranges",
                ),
                ("cross-origin-resource-policy", "cross-origin"),
                ("x-content-type-options", "nosniff"),
                ("referrer-policy", "no-referrer"),
                ("cache-control", "private, no-store"),
                (
                    "content-security-policy",
                    "sandbox allow-scripts; default-src 'none'",
                ),
            ];
            let mut builder = axum::response::Response::builder();
            for (k, v) in shared {
                builder = builder.header(k, v);
            }
            if req.method() == Method::OPTIONS {
                return builder
                    .status(axum::http::StatusCode::NO_CONTENT)
                    .header("access-control-allow-methods", "GET, HEAD, OPTIONS")
                    .header("access-control-allow-headers", "Range")
                    .header("access-control-max-age", "600")
                    .body(axum::body::Body::empty())
                    .unwrap_or_else(|_| {
                        axum::response::IntoResponse::into_response(
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        )
                    });
            }
            let (status, text): (axum::http::StatusCode, &'static [u8]) =
                if req.method() != Method::GET && req.method() != Method::HEAD {
                    (axum::http::StatusCode::METHOD_NOT_ALLOWED, b"Read only.")
                } else {
                    (axum::http::StatusCode::NOT_FOUND, b"Not found.")
                };
            let body = if req.method() == Method::HEAD {
                axum::body::Body::empty()
            } else {
                let chunks = futures_util::stream::once(async move {
                    Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(text))
                });
                axum::body::Body::from_stream(chunks)
            };
            builder
                .status(status)
                .header(
                    axum::http::header::CONTENT_TYPE,
                    "text/plain; charset=utf-8",
                )
                .body(body)
                .unwrap_or_else(|_| {
                    axum::response::IntoResponse::into_response(
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    )
                })
        }
        Route::OwnedMissing => {
            if sent_to_original("OPENRUSTBOT_SERVER") {
                return original::proxy(State(original), req).await;
            }
            openrustbot_server::handle_owned_no_route(&path, req).await
        }
        Route::Proxy => {
            if original.is_standalone() {
                return openrustbot_server::handle_owned_no_route(&path, req).await;
            }
            original::proxy(State(original), req).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route_for(method: Method, raw_target: &str) -> Route {
        let url = auth_rs::parse_request_url(Some(raw_target), 8080).unwrap();
        classify(&method, url.path())
    }

    #[test]
    fn normalized_url_targets_match_ported_routes() {
        // Dot segments and authority-relative double slashes match the same routes as Node's
        // `new URL(req.url, base).pathname`.
        assert_eq!(
            route_for(Method::GET, "/api/auth/../auth/session"),
            Route::AuthSession
        );
        assert_eq!(
            route_for(Method::GET, "/api/./auth/session"),
            Route::AuthSession
        );
        assert_eq!(
            route_for(Method::GET, "//evil.example/api/auth/session"),
            Route::AuthSession
        );
        assert_eq!(
            route_for(Method::GET, "http://127.0.0.1:8080/api/auth/session?x=1"),
            Route::AuthSession
        );
        assert_eq!(route_for(Method::GET, "/x/../api/seats"), Route::Seats);
        assert_eq!(
            route_for(Method::GET, "/.well-known/openmausbot/./environment"),
            Route::Environment
        );
        assert_eq!(
            route_for(Method::GET, "/api/./bots"),
            Route::Server("GET /api/bots")
        );
        assert_eq!(
            route_for(Method::GET, "/api/bots/../bots"),
            Route::Server("GET /api/bots")
        );
        assert_eq!(
            route_for(Method::GET, "//x.example/api/bots"),
            Route::Server("GET /api/bots")
        );
        assert_eq!(
            route_for(Method::GET, "/api/x/../notifications"),
            Route::Server("GET /api/notifications")
        );
        assert_eq!(
            route_for(Method::DELETE, "/api/auth/../auth/sessions/nobody"),
            Route::RevokeSession
        );
        // Trailing slashes on owned /api/* shapes route directly to OwnedMissing (404 no route).
        for trailing in [
            "/api/auth/session/",
            "/api/bots/",
            "/api/auth/pairing/",
            "/api/auth/sessions/",
            "/api/time-zone/",
            "/api/config/",
            "/api/health/",
        ] {
            assert_eq!(
                route_for(Method::GET, trailing),
                Route::OwnedMissing,
                "{trailing}"
            );
        }
        // Extra slashes and percent-encoded path letters under `/api/` are owned missing routes
        // (`404 no route` directly in Rust); uppercase `/API/...` outside `/api/` stays Proxy.
        for owned_missing in ["/api/auth//session", "/api/auth/%73ession"] {
            assert_eq!(
                route_for(Method::GET, owned_missing),
                Route::OwnedMissing,
                "{owned_missing}"
            );
        }
        assert_eq!(route_for(Method::GET, "/API/AUTH/SESSION"), Route::Proxy);
    }

    #[test]
    fn head_and_wrong_methods_on_owned_shapes_route_to_owned_no_route() {
        // HEAD never matches GET handlers; owned shapes answer 404 no route directly (no Allow header).
        for path in [
            "/api/auth/session",
            "/api/bots",
            "/api/notifications",
            "/api/seats",
            "/.well-known/openmausbot/environment",
            "/api/brand",
            "/api/health",
            "/api/section-context",
            "/api/team-memory",
            "/api/team-memory/a.b",
            "/api/threads/bad.id/messages",
        ] {
            assert_eq!(
                route_for(Method::HEAD, path),
                Route::OwnedMissing,
                "HEAD {path}"
            );
        }
        // Wrong methods and malformed dynamic IDs on owned shapes route to OwnedMissing.
        for (method, path) in [
            (Method::OPTIONS, "/api/auth/session"),
            (Method::POST, "/api/auth/session"),
            (Method::PUT, "/api/auth/pairing"),
            (Method::OPTIONS, "/api/bots"),
            (Method::PUT, "/api/bots"),
            (Method::POST, "/.well-known/openmausbot/environment"),
            (Method::POST, "/api/section-context"),
            (Method::DELETE, "/api/section-context"),
            (Method::PATCH, "/api/section-context"),
            (Method::PUT, "/api/team-memory"),
            (Method::PATCH, "/api/team-memory/a.b"),
            (Method::GET, "/api/bots/bad.id"),
            (Method::GET, "/api/threads/bad.id/messages"),
            (Method::POST, "/api/notifications/bad.id/read"),
            (Method::HEAD, "/api/threads/t1/messages/m1/file"),
        ] {
            assert_eq!(
                route_for(method.clone(), path),
                Route::OwnedMissing,
                "{method} {path}"
            );
        }
        // F06 owns PUT /api/bots/order and F15 owns PATCH /api/bots/{id}/model.
        assert_eq!(
            route_for(Method::PUT, "/api/bots/order"),
            Route::Server("PUT /api/bots/order")
        );
        assert_eq!(
            route_for(Method::PATCH, "/api/bots/b1/model"),
            Route::Server("PATCH /api/bots/{id}/model")
        );
        assert_eq!(
            route_for(Method::GET, "/api/bots/b1/model"),
            Route::OwnedMissing
        );
        assert_eq!(
            route_for(Method::POST, "/api/bots/order"),
            Route::OwnedMissing
        );
    }

    #[test]
    fn task_delete_and_thread_routes_keep_exact_method_precedence() {
        assert_eq!(
            route_for(Method::POST, "/api/bots/b1/tasks/delete"),
            Route::Server("POST /api/bots/{id}/tasks/delete")
        );
        assert_eq!(
            route_for(Method::PATCH, "/api/bots/b1/tasks/delete"),
            Route::Server("PATCH /api/bots/{id}/tasks/{thread}")
        );
        assert_eq!(
            route_for(Method::DELETE, "/api/bots/b1/tasks/delete"),
            Route::Server("DELETE /api/bots/{id}/tasks/{thread}")
        );
        assert_eq!(
            route_for(Method::POST, "/api/bots/b1/tasks/t1"),
            Route::Server("POST /api/bots/{id}/tasks/{thread}")
        );
    }

    #[test]
    fn every_internal_route_and_method_is_owned_by_server() {
        for (method, target) in [
            (Method::POST, "/api/internal/hook"),
            (Method::GET, "/api/internal/hook"),
            (Method::HEAD, "/api/internal/hook"),
            (Method::DELETE, "/api/internal/hook"),
            (Method::GET, "/api/internal/agents"),
            (Method::POST, "/api/internal/no-such-route"),
            (Method::GET, "/api/x/../internal/hook"),
            (Method::POST, "/api/internal/mcp-http/agents"),
            (Method::GET, "/api/internal/"),
        ] {
            assert_eq!(
                route_for(method.clone(), target),
                Route::Server("/api/internal/*"),
                "{method} {target}"
            );
        }
        assert_eq!(route_for(Method::GET, "/api/internal"), Route::OwnedMissing);
    }

    #[test]
    fn cli_login_and_email_sign_in_routes_enforce_id_bounds_and_methods() {
        let valid_id = "00000000-0000-4000-8000-000000000099";
        let min_id = "abcdefghijklmnop"; // 16 chars
        let max_id = "a".repeat(64);
        let short_id = "abcdefghijklmno"; // 15 chars
        let long_id = "a".repeat(65);

        assert_eq!(
            route_for(Method::POST, "/api/auth/cli-login"),
            Route::CliLoginStart
        );
        assert_eq!(
            route_for(Method::GET, "/api/auth/cli-login"),
            Route::CliLoginList
        );
        assert_eq!(
            route_for(Method::GET, "/api/auth/../auth/cli-login"),
            Route::CliLoginList
        );
        assert_eq!(
            route_for(Method::POST, &format!("/api/auth/cli-login/{valid_id}")),
            Route::CliLoginPoll
        );
        assert_eq!(
            route_for(Method::POST, &format!("/api/auth/cli-login/{min_id}")),
            Route::CliLoginPoll
        );
        assert_eq!(
            route_for(Method::POST, &format!("/api/auth/cli-login/{max_id}")),
            Route::CliLoginPoll
        );
        assert_eq!(
            route_for(
                Method::POST,
                &format!("/api/auth/cli-login/{valid_id}/allow")
            ),
            Route::CliLoginAnswer
        );
        assert_eq!(
            route_for(
                Method::POST,
                &format!("/api/auth/cli-login/{valid_id}/deny")
            ),
            Route::CliLoginAnswer
        );
        assert_eq!(
            route_for(Method::POST, "/api/auth/email/start"),
            Route::EmailSignInStart
        );
        assert_eq!(
            route_for(Method::POST, "/api/auth/email/verify"),
            Route::EmailSignInVerify
        );

        // Out-of-range ids, wrong methods, and unknown sub-actions under `/api/` all route to
        // OwnedMissing (404 no route directly in Rust).
        for (method, path) in [
            (Method::POST, format!("/api/auth/cli-login/{short_id}")),
            (Method::POST, format!("/api/auth/cli-login/{long_id}")),
            (
                Method::POST,
                format!("/api/auth/cli-login/{short_id}/allow"),
            ),
            (Method::GET, format!("/api/auth/cli-login/{valid_id}")),
            (Method::GET, format!("/api/auth/cli-login/{valid_id}/allow")),
            (Method::HEAD, "/api/auth/cli-login".to_owned()),
            (Method::DELETE, "/api/auth/cli-login".to_owned()),
            (Method::GET, "/api/auth/email/start".to_owned()),
            (Method::GET, "/api/auth/email/verify".to_owned()),
            (
                Method::POST,
                format!("/api/auth/cli-login/{valid_id}/other"),
            ),
        ] {
            assert_eq!(route_for(method, &path), Route::OwnedMissing, "{path}");
        }
    }

    #[test]
    fn f37_f38_f39_edition_and_web_panels_routes_classify_cleanly() {
        assert_eq!(
            route_for(Method::GET, "/api/edition"),
            Route::Server("GET /api/edition")
        );
        assert_eq!(
            route_for(Method::GET, "/api/web-panels"),
            Route::OwnedMissing
        );
        assert_eq!(route_for(Method::GET, "/"), Route::OwnedMissing);
        assert_eq!(
            route_for(Method::GET, "/api/updates/check"),
            Route::Server("GET /api/updates/check")
        );
        assert_eq!(
            route_for(Method::GET, "/api/updates/server"),
            Route::Server("GET /api/updates/server")
        );
        assert_eq!(
            route_for(Method::POST, "/api/updates/server"),
            Route::Server("POST /api/updates/server")
        );
        assert_eq!(
            route_for(Method::GET, "/api/announcements"),
            Route::Server("ANY /api/announcements")
        );
        assert_eq!(
            route_for(Method::POST, "/api/announcements"),
            Route::Server("ANY /api/announcements")
        );
        assert_eq!(
            route_for(Method::GET, "/api/admin-activity"),
            Route::Server("GET /api/admin-activity")
        );
        assert_eq!(
            route_for(Method::GET, "/api/admin-activity.csv"),
            Route::Server("GET /api/admin-activity.csv")
        );
        assert_eq!(
            route_for(Method::GET, "/api/bots/b1/activity"),
            Route::Server("GET /api/bots/{id}/activity")
        );
        assert_eq!(
            route_for(Method::GET, "/api/decisions"),
            Route::Server("GET /api/decisions")
        );
        assert_eq!(
            route_for(Method::GET, "/api/decisions.csv"),
            Route::Server("GET /api/decisions.csv")
        );
        assert_eq!(
            route_for(Method::GET, "/api/diagnostics/bots"),
            Route::Server("GET /api/diagnostics/bots")
        );
        assert_eq!(
            route_for(Method::POST, "/api/diagnostics/launch"),
            Route::Server("POST /api/diagnostics/launch")
        );
        assert_eq!(
            route_for(Method::GET, "/api/fleet"),
            Route::Server("ANY /api/fleet")
        );
        assert_eq!(
            route_for(Method::DELETE, "/api/fleet"),
            Route::Server("ANY /api/fleet")
        );
        assert_eq!(
            route_for(Method::POST, "/api/fleet/workspaces/acme/suspend"),
            Route::Server("ANY /api/fleet/workspaces/{slug}/suspend")
        );
        assert_eq!(
            route_for(Method::GET, "/api/fleet/workspaces/BAD_SLUG"),
            Route::OwnedMissing
        );
        assert_eq!(
            route_for(Method::GET, "/api/plan-usage"),
            Route::Server("GET /api/plan-usage")
        );
        assert_eq!(
            route_for(Method::GET, "/api/threads/t1/events"),
            Route::Server("GET /api/threads/{id}/events")
        );
        assert_eq!(
            route_for(Method::POST, "/api/browser-engine/install"),
            Route::Server("POST /api/browser-engine/install")
        );
        assert_eq!(
            route_for(Method::POST, "/api/keys/test"),
            Route::Server("POST /api/keys/test")
        );
    }

    #[tokio::test]
    async fn serve_static_serves_index_assets_and_spa_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "orb-static-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), "<html>app</html>").unwrap();
        std::fs::write(dir.join("rail.html"), "<html>rail</html>").unwrap();
        std::fs::write(dir.join("assets/main.js"), "console.log(1);").unwrap();

        let root = auth::serve_static("/", &dir).expect("index.html");
        assert_eq!(root.status(), axum::http::StatusCode::OK);
        assert_eq!(root.headers().get("content-type").unwrap(), "text/html");
        assert_eq!(root.headers().get("cache-control").unwrap(), "no-cache");
        assert_eq!(root.headers().get("x-frame-options").unwrap(), "DENY");
        assert_eq!(
            root.headers().get("content-security-policy").unwrap(),
            "frame-ancestors 'none'"
        );
        assert_eq!(
            root.headers().get("referrer-policy").unwrap(),
            "no-referrer"
        );

        let asset = auth::serve_static("/assets/main.js", &dir).expect("asset");
        assert_eq!(
            asset.headers().get("content-type").unwrap(),
            "text/javascript"
        );
        assert_eq!(
            asset.headers().get("cache-control").unwrap(),
            "public, max-age=31536000, immutable"
        );
        assert!(asset.headers().get("x-frame-options").is_none());

        let spa = auth::serve_static("/pair", &dir).expect("spa fallback");
        assert_eq!(spa.headers().get("content-type").unwrap(), "text/html");
        assert_eq!(spa.headers().get("cache-control").unwrap(), "no-cache");

        let empty_dir = dir.join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();
        assert!(auth::serve_static("/", &empty_dir).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
