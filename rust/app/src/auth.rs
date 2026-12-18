//! Front-door authentication gate, session lifecycle, environment identity, and the 14 auth/public
//! HTTP routes of OpenMausBot v0.1.177 (`f02fb41`, `server/index.ts`, `server/environment.ts`,
//! `server/routes/seats.ts`, `server/brand.ts`) wired into the Rust-owned front door (ADR-021).

use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use auth_rs::{
    AuthVia, CLI_LOGIN_POLL_BODY_LIMIT, CLI_LOGIN_START_BODY_LIMIT, CliLogin, CliLoginStartInput,
    EmailSignInAction, EmailSignInBodyInput, EmailSignInDecision, EmailSignInGate,
    EnvironmentDescriptorInput, Exchange, ExchangeResult, Features, LoopbackTrust,
    LoopbackTrustInput, LoopbackTrustResolution, OpenPairing, Options, Policy, PublicSession,
    RequestAuth, ResolveOptions, Scope, SessionCookieOptions, SessionRecord, SessionRegistry,
    SignInAllowList, UserErrorKey, check_email_sign_in_body, check_email_sign_in_gate,
    clear_session_cookie, cookie_max_age_seconds, email_scopes_for_list, environment_descriptor,
    environment_label, from_browser, is_cli_login_id, is_loopback_host, is_proxied, js,
    label_from_user_agent, link_session_refusal, live_scope_refusal, owner_lending_value,
    owner_or_admin, pairing_link_base, pairing_request, parse_cookies, parse_request_url,
    request_origin, request_source, resolve_loopback_trust, resolve_request_auth,
    self_hosted_person_name, serialize_session_cookie, session_cookie_name, user_error,
};
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use openrustbot_server::config::Settings;
use serde_json::{Map, Value, json};

use crate::original::{self, Original, peer_of};
use crate::{owned, owner};

const BODY_LIMIT_BYTES: usize = 1_000_000;

/// Wall-clock source shared by `OwnedAuth` and its `SessionRegistry` (system clock in production,
/// injectable fixed clock in tests).
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// Live auth state held while Rust owns the data directory.
pub struct OwnedAuth {
    pub port: u16,
    pub data_dir: PathBuf,
    pub environment_id: String,
    pub session_cookie: String,
    pub loopback: LoopbackTrustResolution,
    pub policy: Policy,
    pub public_url: Option<String>,
    pub computer_name: Option<String>,
    pub profile_name: Option<String>,
    pub profile_email: Option<String>,
    pub owner_lending_enabled: bool,
    pub live_provider: Option<String>,
    pub static_dir: Option<PathBuf>,
    pub env: HashMap<String, String>,
    pub from_source: bool,
    pub docker: bool,
    pub hosted_workspace: bool,
    pub cloud_home: bool,
    pub sign_in_allow_list: SignInAllowList,
    pub cli_login: Mutex<CliLogin>,
    pub sessions: Mutex<SessionRegistry>,
    clock: Clock,
}

/// Outcome of running the front-door `resolveRequestAuth` gate on a request.
pub enum GateOutcome {
    Allowed {
        auth: RequestAuth,
        reissued_cookie: Option<String>,
    },
    Refused(Response),
}

fn system_now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |since| since.as_millis() as f64)
}

impl OwnedAuth {
    /// Opens `sessions.json` and resolves loopback trust / session policy for a Rust-owned
    /// personal self-hosted data directory using the system clock.
    pub fn open(
        data_dir: &Path,
        port: u16,
        environment_id: String,
        settings: &Settings,
    ) -> Result<Self, String> {
        Self::open_with_clock(
            data_dir,
            port,
            environment_id,
            settings,
            Arc::new(system_now_ms),
        )
    }

    /// Opens `sessions.json` with an explicit clock source so session issuance, lookup, renewal,
    /// cookie `Max-Age`, and audit timestamps all observe the same deterministic clock in tests.
    pub fn open_with_clock(
        data_dir: &Path,
        port: u16,
        environment_id: String,
        settings: &Settings,
        clock: Clock,
    ) -> Result<Self, String> {
        let env = settings.env.clone();
        // Rust binaries have no `.ts` script path; debug builds stand in for a source checkout
        // (`fromSource = true`, `install = "source"`), release builds for a packaged install
        // (ADR-021).
        let from_source = cfg!(debug_assertions);
        let docker = Path::new("/.dockerenv").exists();
        let loopback = resolve_loopback_trust(&LoopbackTrustInput {
            env: env.clone(),
            desktop_managed: false,
            hosted_workspace: false,
            cloud_home: false,
            from_source,
        });
        let policy = Policy::from_env(
            env.get("OMB_SESSION_TTL_DAYS").map(String::as_str),
            env.get("OMB_SESSION_MAX_DAYS").map(String::as_str),
        );
        let session_cookie = session_cookie_name(port, &environment_id);
        let public_url = env
            .get("OMB_PUBLIC_URL")
            .map(|raw| js::trim(raw).trim_end_matches('/').to_owned())
            .filter(|url| !url.is_empty());
        let static_dir = env
            .get("OMB_STATIC_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);

        let sessions_file = data_dir.join("sessions.json");
        let sessions_path = sessions_file
            .to_str()
            .ok_or("sessions.json path is not valid UTF-8")?
            .to_owned();
        let mut options = Options::new(sessions_path);
        let registry_clock = Arc::clone(&clock);
        options.now = Box::new(move || registry_clock());
        options.policy = policy;
        options.recheck_ms = 1_000.0;
        options.portal_membership = false;
        // On a Rust-owned place, `signIn` is empty (non-empty sign-in lists stay with the
        // original). Wiring `email_scopes_snapshot` to an empty allow-list still revokes any
        // leftover email sessions on startup if an allow-list was previously configured and
        // removed, matching `server/index.ts:676-681`.
        options.email_scopes_snapshot = Some(Box::new(|| {
            Ok(email_scopes_for_list(SignInAllowList::default()))
        }));
        let sessions = SessionRegistry::open(options).map_err(|error| error.to_string())?;

        Ok(Self {
            port,
            data_dir: data_dir.to_path_buf(),
            environment_id,
            session_cookie,
            loopback,
            policy,
            public_url,
            computer_name: settings.computer_name.clone(),
            profile_name: settings.person.clone(),
            profile_email: settings.profile_email.clone(),
            owner_lending_enabled: settings.owner_lending_enabled,
            live_provider: settings.live_provider.clone(),
            static_dir,
            env,
            from_source,
            docker,
            hosted_workspace: false,
            cloud_home: false,
            sign_in_allow_list: SignInAllowList::default(),
            cli_login: Mutex::new(CliLogin::new()),
            sessions: Mutex::new(sessions),
            clock,
        })
    }

    fn now_ms(&self) -> f64 {
        (self.clock)()
    }

    /// Persists sessions and removes `sessions.json.open` on shutdown (`server/index.ts:15254`).
    /// Returns `false` when persistence or marker removal failed, matching the original's
    /// `exitCode ||= 1` branch (`server/index.ts:15257`).
    pub fn close(&self) -> bool {
        let mut sessions = self.lock_sessions();
        if sessions.close().is_err() {
            eprintln!(
                "Session persistence failed during shutdown; account sign-in will be required again."
            );
            return false;
        }
        true
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, SessionRegistry> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_cli_login(&self) -> std::sync::MutexGuard<'_, CliLogin> {
        self.cli_login
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `sessions.isLive(sessionId)` (`server/index.ts:14502`).
    pub fn is_session_live(&self, session_id: &str) -> bool {
        self.lock_sessions().is_live(session_id).unwrap_or(false)
    }

    /// `sessions.hasChatOnlyAccess()` (`server/index.ts:1215`): whether any non-admin session or
    /// open non-admin pairing exists, enabling `admin-activity` logging on a personal server.
    pub(crate) fn has_chat_only_access(&self) -> bool {
        self.lock_sessions().has_chat_only_access().unwrap_or(false)
    }

    /// Appends one `AdminActionRow` (before `actor`/`at` insertion) to
    /// `<data_dir>/admin-activity/YYYY-MM.ndjson`, scrubbing `before`/`after` with `audit_values`.
    pub(crate) fn append_admin_action_row(&self, mut row: Map<String, Value>, actor: Value) {
        row.insert("actor".to_owned(), actor);
        append_admin_action(&self.data_dir, self.now_ms(), row);
    }

    /// Registers a session revocation hook (`sessions.onSessionRevoked`, `server/index.ts:4626`).
    pub fn on_session_revoked(&self, listener: Box<dyn FnMut(&str) + Send>) -> auth_rs::Listener {
        self.lock_sessions().on_session_revoked(listener)
    }

    /// `environmentDescriptor` for this personal self-hosted place (`ownHome: true`).
    pub fn environment_descriptor(&self) -> Value {
        environment_descriptor(
            &EnvironmentDescriptorInput {
                environment_id: &self.environment_id,
                desktop_managed: false,
                email_sign_in: false,
                shared_computers: false,
                cloud_home: false,
                cloud_team: false,
                own_home: true,
                label: None,
                from_source: self.from_source,
                docker: self.docker,
            },
            &self.env,
        )
    }

    fn server_name(&self) -> String {
        self.computer_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| environment_label(None, &self.env))
    }

    fn brand_file(&self) -> String {
        self.env
            .get("OMB_BRAND_FILE")
            .filter(|path| !path.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                self.data_dir
                    .join("brand.json")
                    .to_string_lossy()
                    .into_owned()
            })
    }

    fn person_name(&self, session: &SessionRecord) -> String {
        self_hosted_person_name(
            session,
            &[],
            self.profile_name.as_deref(),
            self.profile_email.as_deref(),
        )
    }

    /// `messageSender(auth)` (`server/index.ts:815-819`) on a personal self-hosted server:
    /// loopback carries no sender; a paired session carries `{ name, id }` when
    /// `selfHostedPersonName` yields a non-empty name, or `None` when empty.
    pub fn message_sender(&self, auth: &RequestAuth) -> Option<Value> {
        let RequestAuth::Session { session, .. } = auth else {
            return None;
        };
        let name = self.person_name(session);
        if name.is_empty() {
            return None;
        }
        let id = auth_rs::person_key_for_session(session);
        let mut obj = serde_json::Map::new();
        obj.insert("name".to_owned(), Value::String(name));
        obj.insert("id".to_owned(), Value::String(id));
        Some(Value::Object(obj))
    }

    /// Runs `resolveRequestAuth` and computes the sliding cookie re-issue header for cookie
    /// sessions (`server/index.ts:12528-12546`).
    pub fn evaluate_gate(&self, parts: &Parts, peer: Option<SocketAddr>) -> GateOutcome {
        let raw_target = parts.uri.to_string();
        let url = match parse_request_url(Some(&raw_target), self.port) {
            Ok(url) => url,
            Err(_) => return GateOutcome::Refused(invalid_url_response()),
        };
        self.evaluate_gate_with_url(parts, peer, &url)
    }

    /// Runs `resolveRequestAuth` with a request URL already normalized by `parse_request_url`.
    pub fn evaluate_gate_with_url(
        &self,
        parts: &Parts,
        peer: Option<SocketAddr>,
        url: &url::Url,
    ) -> GateOutcome {
        let auth_req = owner::to_auth_request(&parts.method, &parts.headers, peer);
        // A Live settings save here changes the provider the original reads (`cfg.live?.provider`).
        let live_provider = crate::owned::app()
            .and_then(|app| app.saved_live_provider())
            .unwrap_or_else(|| self.live_provider.clone());
        let restricted = |session: &SessionRecord, method: &str, path: &str, _url: &url::Url| {
            link_session_refusal(session, method, path)
        };
        let scope_refusal =
            |method: &str, path: &str| live_scope_refusal(live_provider.as_deref(), method, path);
        let result = {
            let mut sessions = self.lock_sessions();
            let mut options = ResolveOptions {
                sessions: &mut sessions,
                cookie_name: &self.session_cookie,
                stream_path: "/api/events",
                url,
                loopback_mutation_token: None,
                companion_mutation_token: None,
                features: Features {
                    shared_computers: false,
                },
                loopback_trust: Some(self.loopback.trust),
                cli_owner_token: None,
                trust_local_browser: self.loopback.local_browsers,
                restricted: Some(&restricted),
                scope_refusal: Some(&scope_refusal),
            };
            resolve_request_auth(&auth_req, &mut options)
        };
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                return GateOutcome::Refused(json_response(
                    500,
                    json!({ "error": error.to_string() }),
                    None,
                ));
            }
        };
        let Some(auth) = result.auth else {
            return GateOutcome::Refused(json_response(
                result.status,
                json!({ "error": result.error }),
                None,
            ));
        };
        let reissued_cookie = match &auth {
            RequestAuth::Session {
                session,
                via: AuthVia::Cookie,
                ..
            } => parse_cookies(auth_req.headers.first("cookie"))
                .get(&self.session_cookie)
                .map(|presented| {
                    let secure = request_origin(&auth_req)
                        .is_some_and(|origin| origin.starts_with("https://"));
                    serialize_session_cookie(
                        &self.session_cookie,
                        presented,
                        SessionCookieOptions {
                            secure,
                            max_age_seconds: cookie_max_age_seconds(
                                session.expires_at,
                                self.now_ms(),
                            ),
                        },
                    )
                }),
            _ => None,
        };
        GateOutcome::Allowed {
            auth,
            reissued_cookie,
        }
    }
}

/// `400 {"error":"invalid request URL"}` matching `server/index.ts:12411`.
pub fn invalid_url_response() -> Response {
    json_response(400, json!({ "error": "invalid request URL" }), None)
}

/// Runs the front-door auth gate using the active `OwnedAuth`.
pub fn gate(parts: &Parts, peer: Option<SocketAddr>) -> Option<GateOutcome> {
    let state = owned::auth()?;
    Some(state.evaluate_gate(parts, peer))
}

/// Maps resolved `RequestAuth` on a personal self-hosted server (`CLOUD_TEAM == false`) to its
/// `Viewer` (`server/host/visibility-host.ts:26-30`).
pub fn viewer_for_personal_auth(auth: &RequestAuth) -> openrustbot_server::visibility::Viewer {
    match auth {
        RequestAuth::Loopback { .. } => openrustbot_server::visibility::Viewer::All,
        RequestAuth::Session { scopes, .. } if scopes.contains(&Scope::Admin) => {
            openrustbot_server::visibility::Viewer::All
        }
        RequestAuth::Session { session, .. } => openrustbot_server::visibility::Viewer::Member {
            email: session
                .email
                .as_deref()
                .filter(|email| !email.is_empty())
                .map(str::to_owned),
        },
    }
}

/// Mirrors `serveStatic` (`server/static-files.ts:26-48`) to determine whether a static file or
/// SPA fallback would be served before `resolveRequestAuth`.
fn would_serve_static(path: &str, static_dir: &Path) -> bool {
    let mapped = match path {
        "/" => "/index.html",
        "/rail" => "/rail.html",
        other => other,
    };
    let safe = mapped.replace("..", "");
    let rel = safe.trim_start_matches('/');
    static_dir.join(rel).is_file() || static_dir.join("index.html").is_file()
}

fn static_mime_type(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("html") => "text/html",
        Some("js") => "text/javascript",
        Some("css") => "text/css",
        Some("txt") => "text/plain; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("json") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

/// `serveStatic(res, path, staticDir)` (`server/static-files.ts:26-48`): serves a static asset or
/// SPA `index.html` fallback from `OMB_STATIC_DIR` before authentication, or returns `None`.
pub fn serve_static(path: &str, static_dir: &Path) -> Option<Response> {
    let mapped = match path {
        "/" => "/index.html",
        "/rail" => "/rail.html",
        other => other,
    };
    let safe = mapped.replace("..", "");
    let rel = safe.trim_start_matches('/');
    let file = static_dir.join(rel);
    if file.is_file()
        && let Ok(data) = std::fs::read(&file)
    {
        let content_type = static_mime_type(&file);
        let cache = if content_type == "text/html" {
            Some("no-cache")
        } else if safe.starts_with("/assets/") {
            Some("public, max-age=31536000, immutable")
        } else {
            None
        };
        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type);
        if content_type == "text/html" {
            builder = builder
                .header("content-security-policy", "frame-ancestors 'none'")
                .header("x-frame-options", "DENY")
                .header("referrer-policy", "no-referrer");
        }
        if let Some(cc) = cache {
            builder = builder.header(header::CACHE_CONTROL, cc);
        }
        return Some(
            builder
                .body(Body::from(data))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        );
    }
    let fallback = static_dir.join("index.html");
    if fallback.is_file()
        && let Ok(data) = std::fs::read(&fallback)
    {
        return Some(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/html")
                .header(header::CACHE_CONTROL, "no-cache")
                .header("content-security-policy", "frame-ancestors 'none'")
                .header("x-frame-options", "DENY")
                .header("referrer-policy", "no-referrer")
                .body(Body::from(data))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        );
    }
    None
}

/// `^/api/auth/cli-login/[\w-]{16,64}$` (`server/routes/cli-login.ts:20, 146-149`).
fn is_cli_login_status_path(path: &str) -> bool {
    path.strip_prefix("/api/auth/cli-login/")
        .is_some_and(is_cli_login_id)
}

/// Routes that `server/index.ts` handles before `resolveRequestAuth` (lines 12418-12527) on a
/// personal self-hosted server (where `HOSTED_WORKSPACE`, `CLOUD_HOME`, `CLOUD_TEAM`,
/// `cloudSigned`, and `managedPolicy.remoteAccessRefusal()` are inactive).
pub fn is_pre_gate_path(method: &Method, path: &str, static_dir: Option<&Path>) -> bool {
    // `server/index.ts:12418`
    if *method == Method::GET && path == "/api/health/hosted" {
        return true;
    }
    // `server/index.ts:12444`, `server/mcp-oauth.ts:56` (`MCP_OAUTH_CALLBACK_PATH`, any method)
    if path == "/mcp-oauth/callback" {
        return true;
    }
    // `server/index.ts:12453`, `server/static-files.ts:26-48` (only when `OMB_STATIC_DIR` serves a file)
    if *method == Method::GET
        && !path.starts_with("/api/")
        && !path.starts_with("/.well-known/")
        && static_dir.is_some_and(|dir| would_serve_static(path, dir))
    {
        return true;
    }
    // `server/index.ts:12454`
    if *method == Method::GET && path == "/.well-known/openmausbot/environment" {
        return true;
    }
    // `server/index.ts:12457`
    if *method == Method::GET
        && let Some(token) = path.strip_prefix("/.well-known/openmausbot/domain-check/")
        && token.len() == 64
        && token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return true;
    }
    // `server/index.ts:12463`, `server/routes/email-sign-in.ts:19-20`
    if *method == Method::POST && matches!(path, "/api/auth/email/start" | "/api/auth/email/verify")
    {
        return true;
    }
    // `server/index.ts:12465`, `server/chat-apps.ts:612`, `server/page-files.ts:24, 143-156` (any method)
    if path.starts_with("/api/page-files/") {
        return true;
    }
    // `server/index.ts:12465`, `server/routes/cli-login.ts:20, 140-150`, `shared/cli-login.ts:2`
    if *method == Method::POST && (path == "/api/auth/cli-login" || is_cli_login_status_path(path))
    {
        return true;
    }
    // `server/index.ts:12466, 12501`
    if *method == Method::POST && matches!(path, "/api/auth/pair" | "/api/pair") {
        return true;
    }
    false
}

/// `json(res, status, body)` of the original: `content-type: application/json`, optional
/// `set-cookie`, chunked transfer encoding (no `Content-Length`).
fn json_response(status: u16, body: Value, set_cookie: Option<&str>) -> Response {
    let text = js::stringify(&body);
    let chunks =
        futures_util::stream::once(
            async move { Ok::<_, std::convert::Infallible>(Bytes::from(text)) },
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

/// `/^application\/json\b/i`.
fn is_json_content_type(content_type: Option<&str>) -> bool {
    let Some(ct) = content_type else {
        return false;
    };
    let bytes = ct.as_bytes();
    let prefix = b"application/json";
    if bytes.len() < prefix.len() || !bytes[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return false;
    }
    match bytes.get(prefix.len()) {
        None => true,
        Some(&next) => !(next.is_ascii_alphanumeric() || next == b'_'),
    }
}

/// `readBody(req, limit)` (`server/harness/http.ts:38-81`).
async fn read_json_body_limited(body: Body, limit: usize) -> Result<Value, (u16, String)> {
    let bytes = match axum::body::to_bytes(body, limit + 1).await {
        Ok(bytes) => bytes,
        Err(error) => {
            let text = error.to_string();
            if text.contains("length limit exceeded") {
                return Err((413, "body too large".to_owned()));
            }
            return Err((400, text));
        }
    };
    if bytes.len() > limit {
        return Err((413, "body too large".to_owned()));
    }
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    let decoded = String::from_utf8_lossy(&bytes);
    serde_json::from_str::<Value>(&decoded).map_err(|_| (400, "invalid JSON body".to_owned()))
}

/// `readBody(req, 1_000_000)` (`server/harness/http.ts:38-81`).
async fn read_json_body(body: Body) -> Result<Value, (u16, String)> {
    read_json_body_limited(body, BODY_LIMIT_BYTES).await
}

/// `^[\w-]+$`: matches the original's route id regex before percent-decoding.
fn is_route_id(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn scopes_value(scopes: &[Scope]) -> Value {
    Value::Array(
        scopes
            .iter()
            .map(|scope| Value::from(scope.as_str()))
            .collect(),
    )
}

fn refusal_json(error: &auth_rs::UserError, code: &str) -> Value {
    let mut out = Map::new();
    error.write_into(&mut out);
    out.insert("code".to_owned(), Value::from(code));
    Value::Object(out)
}

/// `adminActorFor(auth, req)` (`server/index.ts:1218-1222, 1087-1096`).
pub(crate) fn admin_actor_for(
    auth: &RequestAuth,
    parts: &Parts,
    peer: Option<SocketAddr>,
) -> Value {
    let auth_req = owner::to_auth_request(&parts.method, &parts.headers, peer);
    admin_actor_value(auth, &auth_req)
}

fn admin_actor_value(auth: &RequestAuth, auth_req: &auth_rs::Request) -> Value {
    let mut out = Map::new();
    match auth {
        RequestAuth::Loopback { trust, .. } => {
            if *trust != Some(LoopbackTrust::Service)
                && (auth_req.headers.exact_str("x-openmausbot-cli") == Some("1")
                    || auth_req.headers.contains_key("x-openmausbot-cli-owner"))
            {
                out.insert("kind".to_owned(), Value::from("cli"));
            } else if *trust == Some(LoopbackTrust::Service) {
                out.insert("kind".to_owned(), Value::from("worker"));
            } else {
                out.insert("kind".to_owned(), Value::from("loopback"));
            }
        }
        RequestAuth::Session { session, .. } => {
            out.insert("kind".to_owned(), Value::from("session"));
            out.insert("sessionId".to_owned(), Value::from(session.id.clone()));
            out.insert("label".to_owned(), Value::from(session.label.clone()));
            if let Some(email) = session.email.as_deref().filter(|e| !e.is_empty()) {
                out.insert("email".to_owned(), Value::from(email));
            }
            if let Some(user_id) = session
                .user_id
                .as_deref()
                .filter(|id| !id.is_empty() && !id.starts_with("portal:"))
            {
                out.insert("userId".to_owned(), Value::from(user_id));
            }
        }
    }
    Value::Object(out)
}

/// Formats UTC `now` as `(YYYY-MM, YYYY-MM-DDTHH:MM:SS.mmmZ)` matching `monthKey` and
/// `Date.prototype.toISOString()`.
fn utc_month_and_iso(now_ms: u128) -> (String, String) {
    let millis = (now_ms % 1_000) as u32;
    let total_secs = (now_ms / 1_000) as i64;
    let secs_of_day = total_secs.rem_euclid(86_400) as u32;
    let days = total_secs.div_euclid(86_400);
    // Howard Hinnant's civil_from_days algorithm (UTC Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    (
        format!("{year:04}-{month:02}"),
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"),
    )
}

/// Appends one `AdminActionRow` to `<data_dir>/admin-activity/YYYY-MM.ndjson` (dir 0o700, file
/// 0o600), fire-and-forget on I/O errors (`server/admin-activity.ts:43-68`).
///
/// Mirrors `server/admin-activity.ts:54-60`: only `before` and `after` are scrubbed with
/// `audit_values` at write time; `target` and `actor` stay verbatim as in the original.
fn append_admin_action(data_dir: &Path, now_ms: f64, mut row: Map<String, Value>) {
    if let Some(Value::Object(before)) = row.get("before") {
        let scrubbed = openrustbot_server::redact::audit_values(before);
        row.insert("before".to_owned(), Value::Object(scrubbed));
    }
    if let Some(Value::Object(after)) = row.get("after") {
        let scrubbed = openrustbot_server::redact::audit_values(after);
        row.insert("after".to_owned(), Value::Object(scrubbed));
    }
    let millis = if now_ms.is_finite() && now_ms >= 0.0 {
        now_ms as u128
    } else {
        0
    };
    let (month, iso) = utc_month_and_iso(millis);
    row.insert("at".to_owned(), Value::from(iso));
    let dir = data_dir.join("admin-activity");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if builder.create(&dir).is_err() {
        return;
    }
    let file = dir.join(format!("{month}.ndjson"));
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut handle) = options.open(&file) {
        let _ = writeln!(handle, "{}", js::stringify(&Value::Object(row)));
    }
}

fn record_pairing_create_audit(
    data_dir: &Path,
    now_ms: f64,
    pairing: &auth_rs::PublicPairing,
    actor: Value,
) {
    let mut target = Map::new();
    target.insert("kind".to_owned(), Value::from("pairing"));
    target.insert("name".to_owned(), Value::from(pairing.label.clone()));

    let mut after = Map::new();
    after.insert("label".to_owned(), Value::from(pairing.label.clone()));
    after.insert("scopes".to_owned(), scopes_value(&pairing.scopes));

    // Key order matches `{ ...row, actor, at }` in `server/index.ts:1270,1326` + `admin-activity.ts:55`.
    let mut row = Map::new();
    row.insert("category".to_owned(), Value::from("session"));
    row.insert("action".to_owned(), Value::from("pairing.create"));
    row.insert("target".to_owned(), Value::Object(target));
    row.insert("after".to_owned(), Value::Object(after));
    row.insert("actor".to_owned(), actor);
    append_admin_action(data_dir, now_ms, row);
}

fn record_session_revoke_audit(
    data_dir: &Path,
    now_ms: f64,
    session: &PublicSession,
    actor: Value,
) {
    let mut target = Map::new();
    target.insert("kind".to_owned(), Value::from("session"));
    target.insert("id".to_owned(), Value::from(session.id.clone()));
    target.insert(
        "name".to_owned(),
        Value::from(
            session
                .email
                .clone()
                .unwrap_or_else(|| session.label.clone()),
        ),
    );

    let mut before = Map::new();
    before.insert("label".to_owned(), Value::from(session.label.clone()));
    if let Some(email) = session.email.as_deref().filter(|e| !e.is_empty()) {
        before.insert("email".to_owned(), Value::from(email));
    }
    before.insert("scopes".to_owned(), scopes_value(&session.scopes));

    let mut row = Map::new();
    row.insert("category".to_owned(), Value::from("session"));
    row.insert("action".to_owned(), Value::from("session.revoke"));
    row.insert("target".to_owned(), Value::Object(target));
    row.insert("before".to_owned(), Value::Object(before));
    row.insert("actor".to_owned(), actor);
    append_admin_action(data_dir, now_ms, row);
}

/// `GET /.well-known/openmausbot/environment` (public).
pub async fn handle_environment(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    json_response(200, state.environment_descriptor(), None)
}

/// `POST /api/auth/pair` (public).
pub async fn handle_pair(req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (parts, body) = req.into_parts();
    handle_pair_with_state(state, parts, body).await
}

async fn handle_pair_with_state(state: &OwnedAuth, parts: Parts, body: Body) -> Response {
    let auth_req = owner::to_auth_request(&parts.method, &parts.headers, peer_of(&parts));
    let content_type = auth_req.headers.first("content-type");
    if !is_json_content_type(content_type) {
        return json_response(
            415,
            json!({
                "error": "send the pairing code as JSON (content-type: application/json)",
                "code": "pairing_bad_request",
            }),
            None,
        );
    }
    let body = match read_json_body(body).await {
        Ok(value) => value,
        Err((status, error)) => return json_response(status, json!({ "error": error }), None),
    };
    let code = body.get("code").and_then(Value::as_str).unwrap_or("");
    let wants_cookie = body.get("cookie") == Some(&Value::Bool(true));
    let label = body.get("label").and_then(Value::as_str).unwrap_or("");
    let attempt_id = body
        .get("attemptId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let browser = body.get("browser") == Some(&Value::Bool(true));

    if browser && body.get("preview") == Some(&Value::Bool(true)) {
        let preview = {
            let mut sessions = state.lock_sessions();
            sessions.preview_browser_sign_in(code)
        };
        return match preview {
            Ok(Some((owner, expires_at))) => {
                let mut out = Map::new();
                if let Some(owner) = owner {
                    out.insert("owner".to_owned(), Value::from(owner));
                }
                out.insert("expiresAt".to_owned(), js::number(expires_at));
                json_response(200, Value::Object(out), None)
            }
            Ok(None) => json_response(
                401,
                refusal_json(
                    &user_error(UserErrorKey::PairLinkExpired, None),
                    "pairing_link_expired",
                ),
                None,
            ),
            Err(error) => json_response(500, json!({ "error": error.to_string() }), None),
        };
    }

    if browser && !wants_cookie {
        return json_response(
            400,
            json!({
                "error": "a browser sign-in sets this browser's cookie; send cookie: true",
                "code": "pairing_bad_request",
            }),
            None,
        );
    }

    let source = request_source(&auth_req);
    let fallback_label = label_from_user_agent(auth_req.headers.first("user-agent"));
    let exchanged = {
        let mut sessions = state.lock_sessions();
        sessions.exchange(&Exchange {
            code: code.to_owned(),
            label: label.to_owned(),
            source: source.clone(),
            fallback_label: Some(fallback_label),
            attempt_id,
            browser,
        })
    };
    let result = match exchanged {
        Ok(result) => result,
        Err(error) => return json_response(500, json!({ "error": error.to_string() }), None),
    };
    match result {
        ExchangeResult::Refused {
            status,
            code,
            error,
        } => {
            eprintln!("pairing refused from {source}: {}", error.error);
            json_response(status, refusal_json(&error, &code), None)
        }
        ExchangeResult::Opened { token, session } => {
            let environment = state.environment_descriptor();
            if wants_cookie {
                if browser
                    && let Some(prev_token) = parse_cookies(auth_req.headers.first("cookie"))
                        .get(&state.session_cookie)
                        .cloned()
                {
                    let mut sessions = state.lock_sessions();
                    if let Ok(Some(previous)) = sessions.authenticate(Some(&prev_token))
                        && previous.id != session.id
                    {
                        let _ = sessions.revoke(&previous.id);
                    }
                }
                let secure =
                    request_origin(&auth_req).is_some_and(|origin| origin.starts_with("https://"));
                let cookie = serialize_session_cookie(
                    &state.session_cookie,
                    &token,
                    SessionCookieOptions {
                        secure,
                        max_age_seconds: cookie_max_age_seconds(session.expires_at, state.now_ms()),
                    },
                );
                let mut out = Map::new();
                out.insert("session".to_owned(), session.to_value());
                out.insert("environment".to_owned(), environment);
                json_response(200, Value::Object(out), Some(&cookie))
            } else {
                let mut out = Map::new();
                out.insert("token".to_owned(), Value::from(token));
                out.insert("session".to_owned(), session.to_value());
                out.insert("environment".to_owned(), environment);
                json_response(200, Value::Object(out), None)
            }
        }
    }
}

/// `POST /api/pair` (public companion pairing route).
pub async fn handle_companion_pair(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, body) = req.into_parts();
    handle_companion_pair_with_state(state, parts, body).await
}

async fn handle_companion_pair_with_state(state: &OwnedAuth, parts: Parts, body: Body) -> Response {
    let auth_req = owner::to_auth_request(&parts.method, &parts.headers, peer_of(&parts));
    let content_type = auth_req.headers.first("content-type");
    if !is_json_content_type(content_type) {
        return json_response(
            415,
            json!({
                "error": "send the pairing credential as JSON (content-type: application/json)",
                "code": "pairing_bad_request",
            }),
            None,
        );
    }
    let body = match read_json_body(body).await {
        Ok(value) => value,
        Err((status, error)) => return json_response(status, json!({ "error": error }), None),
    };
    let credential = body
        .get("credential")
        .and_then(Value::as_str)
        .or_else(|| body.get("code").and_then(Value::as_str))
        .unwrap_or("");
    let label = body.get("deviceName").and_then(Value::as_str).unwrap_or("");
    let attempt_id = body
        .get("pairRequestId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let source = request_source(&auth_req);
    let fallback_label = label_from_user_agent(auth_req.headers.first("user-agent"));
    let exchanged = {
        let mut sessions = state.lock_sessions();
        sessions.exchange(&Exchange {
            code: credential.to_owned(),
            label: label.to_owned(),
            source: source.clone(),
            fallback_label: Some(fallback_label),
            attempt_id,
            browser: false,
        })
    };
    let result = match exchanged {
        Ok(result) => result,
        Err(error) => return json_response(500, json!({ "error": error.to_string() }), None),
    };
    match result {
        ExchangeResult::Refused {
            status,
            code,
            error,
        } => {
            eprintln!("pairing refused from {source}: {}", error.error);
            json_response(status, refusal_json(&error, &code), None)
        }
        ExchangeResult::Opened { token, session } => {
            let mut device = Map::new();
            device.insert("id".to_owned(), Value::from(session.id));
            device.insert("name".to_owned(), Value::from(session.label));
            device.insert("createdAt".to_owned(), js::number(session.created_at));
            device.insert("lastSeenAt".to_owned(), js::number(session.last_seen_at));

            let mut out = Map::new();
            out.insert("token".to_owned(), Value::from(token));
            out.insert("device".to_owned(), Value::Object(device));
            out.insert("serverName".to_owned(), Value::from(state.server_name()));
            json_response(200, Value::Object(out), None)
        }
    }
}

/// `GET /api/auth/session` (gated, client scope).
pub async fn handle_session(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, _body) = req.into_parts();
    handle_session_with_state(state, parts)
}

fn handle_session_with_state(state: &OwnedAuth, parts: Parts) -> Response {
    let (auth, reissued) = match state.evaluate_gate(&parts, peer_of(&parts)) {
        GateOutcome::Allowed {
            auth,
            reissued_cookie,
        } => (auth, reissued_cookie),
        GateOutcome::Refused(response) => return response,
    };
    let mut out = Map::new();
    match auth {
        RequestAuth::Loopback { scopes, trust, .. } => {
            out.insert("kind".to_owned(), Value::from("loopback"));
            out.insert("scopes".to_owned(), scopes_value(&scopes));
            out.insert(
                "environmentId".to_owned(),
                Value::from(state.environment_id.clone()),
            );
            if let Some(trust) = trust {
                out.insert("trust".to_owned(), Value::from(trust.as_str()));
            }
        }
        RequestAuth::Session {
            session,
            via,
            scopes,
        } => {
            out.insert("kind".to_owned(), Value::from("session"));
            out.insert("id".to_owned(), Value::from(session.id));
            out.insert("label".to_owned(), Value::from(session.label));
            out.insert("scopes".to_owned(), scopes_value(&scopes));
            out.insert("expiresAt".to_owned(), js::number(session.expires_at));
            out.insert("via".to_owned(), Value::from(via.as_str()));
            out.insert(
                "environmentId".to_owned(),
                Value::from(state.environment_id.clone()),
            );
            if let Some(email) = session.email.as_deref().filter(|e| !e.is_empty()) {
                out.insert("email".to_owned(), Value::from(email));
            }
            if let Some(owner) = session.owner.as_deref().filter(|o| !o.is_empty()) {
                out.insert("owner".to_owned(), Value::from(owner));
            }
            // On a personal self-hosted server (`oneOwner == true`), any admin session is the owner.
            if scopes.contains(&Scope::Admin) {
                out.insert("own".to_owned(), Value::Bool(true));
                if state.owner_lending_enabled {
                    out.insert("lending".to_owned(), owner_lending_value());
                }
            }
        }
    }
    json_response(200, Value::Object(out), reissued.as_deref())
}

/// `POST /api/auth/stream-ticket` (gated, client scope).
pub async fn handle_stream_ticket(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, _body) = req.into_parts();
    let (auth, reissued) = match state.evaluate_gate(&parts, peer_of(&parts)) {
        GateOutcome::Allowed {
            auth,
            reissued_cookie,
        } => (auth, reissued_cookie),
        GateOutcome::Refused(response) => return response,
    };
    match auth {
        RequestAuth::Loopback { .. } => json_response(
            200,
            json!({ "ticket": null, "reason": "loopback needs no ticket" }),
            reissued.as_deref(),
        ),
        RequestAuth::Session { session, .. } => {
            let issued = {
                let mut sessions = state.lock_sessions();
                sessions.issue_stream_ticket(&session.id)
            };
            match issued {
                Ok(ticket) => {
                    let mut out = Map::new();
                    out.insert("ticket".to_owned(), Value::from(ticket.ticket));
                    out.insert("expiresAt".to_owned(), js::number(ticket.expires_at));
                    json_response(200, Value::Object(out), reissued.as_deref())
                }
                Err(error) => json_response(
                    500,
                    json!({ "error": error.to_string() }),
                    reissued.as_deref(),
                ),
            }
        }
    }
}

/// `POST /api/auth/logout` (gated, client scope).
pub async fn handle_logout(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, _body) = req.into_parts();
    let (auth, _reissued) = match state.evaluate_gate(&parts, peer_of(&parts)) {
        GateOutcome::Allowed {
            auth,
            reissued_cookie,
        } => (auth, reissued_cookie),
        GateOutcome::Refused(response) => return response,
    };
    if let RequestAuth::Session { session, .. } = auth {
        let mut sessions = state.lock_sessions();
        if let Err(error) = sessions.revoke(&session.id) {
            return json_response(500, json!({ "error": error.to_string() }), None);
        }
    }
    let cleared = clear_session_cookie(&state.session_cookie);
    json_response(200, json!({ "ok": true }), Some(&cleared))
}

/// `GET /api/auth/pairing` (gated, admin scope).
pub async fn handle_list_pairings(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, _body) = req.into_parts();
    let (_auth, reissued) = match state.evaluate_gate(&parts, peer_of(&parts)) {
        GateOutcome::Allowed {
            auth,
            reissued_cookie,
        } => (auth, reissued_cookie),
        GateOutcome::Refused(response) => return response,
    };
    let pairings = {
        let mut sessions = state.lock_sessions();
        sessions.open_pairings()
    };
    match pairings {
        Ok(list) => {
            let mut out = Map::new();
            out.insert(
                "pairings".to_owned(),
                Value::Array(list.iter().map(auth_rs::PublicPairing::to_value).collect()),
            );
            out.insert(
                "publicUrl".to_owned(),
                state.public_url.as_deref().map_or(Value::Null, Value::from),
            );
            json_response(200, Value::Object(out), reissued.as_deref())
        }
        Err(error) => json_response(
            500,
            json!({ "error": error.to_string() }),
            reissued.as_deref(),
        ),
    }
}

/// `POST /api/auth/pairing` (gated, admin scope).
pub async fn handle_create_pairing(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, body) = req.into_parts();
    handle_create_pairing_with_state(state, parts, body).await
}

async fn handle_create_pairing_with_state(state: &OwnedAuth, parts: Parts, body: Body) -> Response {
    let (auth, reissued) = match state.evaluate_gate(&parts, peer_of(&parts)) {
        GateOutcome::Allowed {
            auth,
            reissued_cookie,
        } => (auth, reissued_cookie),
        GateOutcome::Refused(response) => return response,
    };
    let shared_at_start = {
        let mut sessions = state.lock_sessions();
        sessions.has_chat_only_access().unwrap_or(false)
    };
    let body = match read_json_body(body).await {
        Ok(value) => value,
        Err((status, error)) => {
            return json_response(status, json!({ "error": error }), reissued.as_deref());
        }
    };
    if let RequestAuth::Session { session, .. } = &auth {
        let live = {
            let mut sessions = state.lock_sessions();
            sessions.is_live(&session.id)
        };
        match live {
            Ok(true) => {}
            Ok(false) => {
                return json_response(
                    401,
                    json!({
                        "error": "Your session ended. Sign in again before creating a pairing code."
                    }),
                    reissued.as_deref(),
                );
            }
            Err(error) => {
                return json_response(
                    500,
                    json!({ "error": error.to_string() }),
                    reissued.as_deref(),
                );
            }
        }
    }
    let requested = match pairing_request(&body, state.policy) {
        Ok(requested) => requested,
        Err(error) => return json_response(400, json!({ "error": error }), reissued.as_deref()),
    };
    let (opened, audit_pairing) = {
        let mut sessions = state.lock_sessions();
        let opened = match sessions.open_pairing(OpenPairing {
            scopes: requested.scopes,
            label: requested.label,
            ttl_ms: requested.ttl_ms,
            token_ttl_ms: requested.token_ttl_ms,
            ..Default::default()
        }) {
            Ok(opened) => opened,
            Err(error) => {
                return json_response(
                    500,
                    json!({ "error": error.to_string() }),
                    reissued.as_deref(),
                );
            }
        };
        let recording = shared_at_start || sessions.has_chat_only_access().unwrap_or(false);
        let audit_pairing = if recording {
            sessions
                .open_pairings()
                .ok()
                .and_then(|list| list.into_iter().find(|candidate| candidate.id == opened.id))
        } else {
            None
        };
        (opened, audit_pairing)
    };
    let auth_req = owner::to_auth_request(&parts.method, &parts.headers, peer_of(&parts));
    if let Some(pairing) = &audit_pairing {
        let actor = admin_actor_value(&auth, &auth_req);
        record_pairing_create_audit(&state.data_dir, state.now_ms(), pairing, actor);
    }

    let origin_for_link = match &auth {
        RequestAuth::Session { .. } => request_origin(&auth_req),
        RequestAuth::Loopback { .. } => None,
    };
    let base = pairing_link_base(state.public_url.as_deref(), origin_for_link.as_deref());
    let code = pairing_code_rs::port::format_pairing_code(opened.code.clone())
        .unwrap_or_else(|_| opened.code.clone());
    let server_name = state.server_name();
    let invite_url = base.as_deref().and_then(|base_url| {
        pairing_link_rs::port::phone_pairing_link(json!({
            "address": base_url,
            "token": opened.credential,
            "name": server_name,
        }))
        .ok()
        .flatten()
    });

    let mut out = Map::new();
    out.insert("id".to_owned(), Value::from(opened.id));
    out.insert("code".to_owned(), Value::from(code.clone()));
    out.insert("credential".to_owned(), Value::from(opened.credential));
    out.insert("expiresAt".to_owned(), js::number(opened.expires_at));
    out.insert(
        "url".to_owned(),
        base.as_deref().map_or(Value::Null, |base_url| {
            Value::from(format!("{base_url}/pair#code={code}"))
        }),
    );
    out.insert(
        "inviteUrl".to_owned(),
        invite_url.map_or(Value::Null, Value::from),
    );
    out.insert("serverName".to_owned(), Value::from(server_name));
    // Outside Electron (`DESKTOP_MANAGED=false`), `phoneSecrets.ready` is always `false`.
    out.insert("phoneSecrets".to_owned(), Value::Bool(false));
    out.insert(
        "hint".to_owned(),
        if base.is_some() {
            Value::Null
        } else {
            Value::from(
                "this server has no public address to put in a link: set OMB_PUBLIC_URL, or open /pair on the address you use and type the code",
            )
        },
    );
    json_response(200, Value::Object(out), reissued.as_deref())
}

/// `DELETE /api/auth/pairing/{id}` (gated, admin scope).
pub async fn handle_cancel_pairing(
    original: &Original,
    normalized_path: &str,
    req: Request,
) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, _body) = req.into_parts();
    let (_auth, reissued) = match state.evaluate_gate(&parts, peer_of(&parts)) {
        GateOutcome::Allowed {
            auth,
            reissued_cookie,
        } => (auth, reissued_cookie),
        GateOutcome::Refused(response) => return response,
    };
    let id = normalized_path
        .strip_prefix("/api/auth/pairing/")
        .unwrap_or_default();
    if !is_route_id(id) {
        return json_response(
            404,
            json!({ "error": format!("no route: DELETE {normalized_path}") }),
            reissued.as_deref(),
        );
    }
    let cancelled = {
        let mut sessions = state.lock_sessions();
        sessions.cancel_pairing(id)
    };
    if cancelled {
        json_response(200, json!({ "ok": true }), reissued.as_deref())
    } else {
        json_response(
            404,
            json!({ "error": "no such pairing code" }),
            reissued.as_deref(),
        )
    }
}

/// `GET /api/auth/sessions` (gated, admin scope).
pub async fn handle_list_sessions(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, _body) = req.into_parts();
    handle_list_sessions_with_state(state, parts)
}

fn handle_list_sessions_with_state(state: &OwnedAuth, parts: Parts) -> Response {
    let (auth, reissued) = match state.evaluate_gate(&parts, peer_of(&parts)) {
        GateOutcome::Allowed {
            auth,
            reissued_cookie,
        } => (auth, reissued_cookie),
        GateOutcome::Refused(response) => return response,
    };
    let listed = {
        let mut sessions = state.lock_sessions();
        let namer = |record: &SessionRecord| state.person_name(record);
        sessions.list(Some(&namer))
    };
    match listed {
        Ok(list) => {
            let mut out = Map::new();
            out.insert(
                "sessions".to_owned(),
                Value::Array(list.iter().map(PublicSession::to_value).collect()),
            );
            out.insert(
                "current".to_owned(),
                match auth {
                    RequestAuth::Session { session, .. } => Value::from(session.id),
                    RequestAuth::Loopback { .. } => Value::Null,
                },
            );
            json_response(200, Value::Object(out), reissued.as_deref())
        }
        Err(error) => json_response(
            500,
            json!({ "error": error.to_string() }),
            reissued.as_deref(),
        ),
    }
}

/// `DELETE /api/auth/sessions/{id}` (gated, admin scope).
pub async fn handle_revoke_session(
    original: &Original,
    normalized_path: &str,
    req: Request,
) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, _body) = req.into_parts();
    handle_revoke_session_with_state(state, normalized_path, parts)
}

fn handle_revoke_session_with_state(
    state: &OwnedAuth,
    normalized_path: &str,
    parts: Parts,
) -> Response {
    let (auth, mut set_cookie) = match state.evaluate_gate(&parts, peer_of(&parts)) {
        GateOutcome::Allowed {
            auth,
            reissued_cookie,
        } => (auth, reissued_cookie),
        GateOutcome::Refused(response) => return response,
    };
    let id = normalized_path
        .strip_prefix("/api/auth/sessions/")
        .unwrap_or_default();
    if !is_route_id(id) {
        return json_response(
            404,
            json!({ "error": format!("no route: DELETE {normalized_path}") }),
            set_cookie.as_deref(),
        );
    }
    let (revoked, audit_before) = {
        let mut sessions = state.lock_sessions();
        let shared_at_start = sessions.has_chat_only_access().unwrap_or(false);
        let before = sessions
            .list(None)
            .ok()
            .and_then(|list| list.into_iter().find(|session| session.id == id));
        let revoked = match sessions.revoke(id) {
            Ok(revoked) => revoked,
            Err(error) => {
                return json_response(
                    500,
                    json!({ "error": error.to_string() }),
                    set_cookie.as_deref(),
                );
            }
        };
        let recording = shared_at_start || sessions.has_chat_only_access().unwrap_or(false);
        let audit_before = if revoked && recording { before } else { None };
        (revoked, audit_before)
    };
    if let Some(before) = &audit_before {
        let auth_req = owner::to_auth_request(&parts.method, &parts.headers, peer_of(&parts));
        let actor = admin_actor_value(&auth, &auth_req);
        record_session_revoke_audit(&state.data_dir, state.now_ms(), before, actor);
    }
    if let RequestAuth::Session { session, .. } = &auth
        && session.id == id
    {
        set_cookie = Some(clear_session_cookie(&state.session_cookie));
    }
    if revoked {
        json_response(200, json!({ "ok": true }), set_cookie.as_deref())
    } else {
        json_response(
            404,
            json!({ "error": "no such session" }),
            set_cookie.as_deref(),
        )
    }
}

/// `GET /api/seats` (gated, admin scope).
pub async fn handle_seats(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, _body) = req.into_parts();
    let (_auth, reissued) = match state.evaluate_gate(&parts, peer_of(&parts)) {
        GateOutcome::Allowed {
            auth,
            reissued_cookie,
        } => (auth, reissued_cookie),
        GateOutcome::Refused(response) => return response,
    };
    let listed = {
        let mut sessions = state.lock_sessions();
        sessions.list(None)
    };
    match listed {
        Ok(list) => {
            let seats = auth_rs::seat_count(&[], &[], &list);
            json_response(200, json!({ "seats": seats }), reissued.as_deref())
        }
        Err(error) => json_response(
            500,
            json!({ "error": error.to_string() }),
            reissued.as_deref(),
        ),
    }
}

/// `reportableServerVersion()` (`server/environment.ts:94-113`): checks trimmed `OMB_APP_VERSION`
/// first, falls back to the pinned release version (`owned::VERSION`), and omits non-release
/// strings that do not match `RELEASE_VERSION`.
fn reportable_server_version(env: &HashMap<String, String>) -> Option<String> {
    static RELEASE_VERSION: OnceLock<regex::Regex> = OnceLock::new();
    let re = RELEASE_VERSION.get_or_init(|| {
        regex::Regex::new(
            r"^[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$",
        )
        .expect("valid RELEASE_VERSION regex")
    });
    let candidate = env
        .get("OMB_APP_VERSION")
        .map(|raw| js::trim(raw))
        .filter(|value| !value.is_empty())
        .unwrap_or(owned::VERSION);
    re.is_match(candidate).then(|| candidate.to_owned())
}

fn handle_health_with_state(
    state: &OwnedAuth,
    parts: &Parts,
    doctor: Option<&doctor_rs::DoctorSummary>,
) -> Response {
    match state.evaluate_gate(parts, peer_of(parts)) {
        GateOutcome::Refused(_) => json_response(200, json!({ "app": "openmausbot" }), None),
        GateOutcome::Allowed {
            reissued_cookie, ..
        } => {
            let mut body = Map::new();
            body.insert("app".to_owned(), Value::String("openmausbot".to_owned()));
            if let Some(version) = reportable_server_version(&state.env) {
                body.insert("version".to_owned(), Value::String(version));
            }
            body.insert("pid".to_owned(), json!(std::process::id()));
            body.insert("static".to_owned(), Value::Bool(state.static_dir.is_some()));
            body.insert(
                "capabilities".to_owned(),
                json!({
                    "guardedMessages": 1,
                    "guardedRequests": 1,
                    "guardedFullAccess": 1,
                    "guardedOnBehalfOf": 1,
                }),
            );
            body.insert("box".to_owned(), Value::String("off".to_owned()));
            if let Some(summary) = doctor {
                body.insert("doctor".to_owned(), summary.to_json());
            }
            json_response(200, Value::Object(body), reissued_cookie.as_deref())
        }
    }
}

/// `GET /api/health` (`server/index.ts:12548-12550`, `server/routes/status.ts:55-62`):
/// unauthenticated callers receive only `{"app":"openmausbot"}`; loopback owner and paired
/// sessions (admin or client) receive the full health payload with `doctorSummary()`.
pub async fn handle_health(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, _body) = req.into_parts();
    handle_health_with_state(state, &parts, owned::doctor_summary())
}

/// `GET /api/brand` (public; custom `brand.json` refused with `501`, absent file returns default).
pub async fn handle_brand(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, _body) = req.into_parts();
    let reissued = match state.evaluate_gate(&parts, peer_of(&parts)) {
        GateOutcome::Allowed {
            reissued_cookie, ..
        } => reissued_cookie,
        GateOutcome::Refused(_) => None,
    };
    let file = state.brand_file();
    if Path::new(&file).exists() {
        return owned::not_ported("GET /api/brand with a custom brand.json file");
    }
    let mut brand = Map::new();
    brand.insert("name".to_owned(), Value::from("OpenMausBot"));
    let mut out = Map::new();
    out.insert("brand".to_owned(), Value::Object(brand));
    out.insert("source".to_owned(), Value::from("default"));
    out.insert("file".to_owned(), Value::from(file));
    json_response(200, Value::Object(out), reissued.as_deref())
}

fn broadcast_cli_login_changed() {
    if let Some(app) = owned::app() {
        app.hub.broadcast(openmausbot_runtime::hub::Event {
            payload: json!({ "kind": "cli-login" }),
            member: openmausbot_runtime::hub::MemberPayload::Withheld,
            person: None,
            form: None,
        });
    }
}

/// `POST /api/auth/cli-login` (pre-gate, `server/routes/cli-login.ts:89-120`).
pub async fn handle_cli_login_start(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, body) = req.into_parts();
    handle_cli_login_start_with_state(state, parts, body).await
}

async fn handle_cli_login_start_with_state(
    state: &OwnedAuth,
    parts: Parts,
    body: Body,
) -> Response {
    let auth_req = owner::to_auth_request(&parts.method, &parts.headers, peer_of(&parts));
    let is_json = is_json_content_type(auth_req.headers.first("content-type"));
    let browser = from_browser(&auth_req);
    let refusal = state
        .hosted_workspace
        .then_some("Sign in through the workspace portal.");
    let local = !is_proxied(&auth_req) && is_loopback_host(auth_req.headers.first("host"));
    let loopback_refusal = (state.loopback.trust == LoopbackTrust::Service).then_some(
        "on this shared server a program here may not ask to sign in: run openmausbot login on your own computer",
    );

    // Check pre-body guards first so non-JSON / browser / portal / service refusals do not read the body.
    let parsed_body =
        if is_json && !browser && refusal.is_none() && !(local && loopback_refusal.is_some()) {
            read_json_body_limited(body, CLI_LOGIN_START_BODY_LIMIT)
                .await
                .ok()
        } else {
            None
        };

    let source = request_source(&auth_req);
    let now_ms = state.now_ms();
    let result = {
        let mut cli = state.lock_cli_login();
        let mut sessions = state.lock_sessions();
        cli.start(
            CliLoginStartInput {
                is_json_content_type: is_json,
                from_browser: browser,
                refusal,
                local,
                loopback_refusal,
                source,
                body: parsed_body.as_ref(),
                now_ms,
            },
            &mut sessions,
        )
    };
    for _ in 0..result.change_count {
        broadcast_cli_login_changed();
    }
    json_response(result.status, result.body, None)
}

/// `POST /api/auth/cli-login/{id}` (pre-gate, `server/routes/cli-login.ts:122-137`).
pub async fn handle_cli_login_poll(
    original: &Original,
    normalized_path: &str,
    req: Request,
) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let id = normalized_path
        .strip_prefix("/api/auth/cli-login/")
        .unwrap_or_default();
    let (parts, body) = req.into_parts();
    handle_cli_login_poll_with_state(state, id, parts, body).await
}

async fn handle_cli_login_poll_with_state(
    state: &OwnedAuth,
    id: &str,
    parts: Parts,
    body: Body,
) -> Response {
    let auth_req = owner::to_auth_request(&parts.method, &parts.headers, peer_of(&parts));
    let is_json = is_json_content_type(auth_req.headers.first("content-type"));
    let parsed_body = if is_json {
        read_json_body_limited(body, CLI_LOGIN_POLL_BODY_LIMIT)
            .await
            .ok()
    } else {
        None
    };
    let now_ms = state.now_ms();
    let (status, response_body) = {
        let mut cli = state.lock_cli_login();
        let mut sessions = state.lock_sessions();
        cli.poll(
            id,
            is_json,
            parsed_body.as_ref(),
            now_ms,
            &mut sessions,
            || state.environment_descriptor(),
        )
    };
    json_response(status, response_body, None)
}

/// `GET /api/auth/cli-login` (gated, owner/admin scope, `server/routes/cli-login.ts:171-178`).
pub async fn handle_cli_login_list(original: &Original, req: Request) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, _body) = req.into_parts();
    handle_cli_login_list_with_state(state, parts)
}

fn handle_cli_login_list_with_state(state: &OwnedAuth, parts: Parts) -> Response {
    let (auth, reissued) = match state.evaluate_gate(&parts, peer_of(&parts)) {
        GateOutcome::Allowed {
            auth,
            reissued_cookie,
        } => (auth, reissued_cookie),
        GateOutcome::Refused(response) => return response,
    };
    if !owner_or_admin(&auth) {
        return json_response(
            403,
            json!({ "error": "only the owner or an admin allows a terminal" }),
            reissued.as_deref(),
        );
    }
    let now_ms = state.now_ms();
    let (requests, changed) = {
        let mut cli = state.lock_cli_login();
        let mut sessions = state.lock_sessions();
        cli.waiting(now_ms, &mut sessions)
    };
    if changed {
        broadcast_cli_login_changed();
    }
    json_response(200, json!({ "requests": requests }), reissued.as_deref())
}

/// `POST /api/auth/cli-login/{id}/(allow|deny)` (gated, owner/admin scope, `server/routes/cli-login.ts:171-186`).
pub async fn handle_cli_login_answer(
    original: &Original,
    normalized_path: &str,
    req: Request,
) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let rest = normalized_path
        .strip_prefix("/api/auth/cli-login/")
        .unwrap_or_default();
    let Some((id, action)) = rest.split_once('/') else {
        return json_response(
            404,
            json!({ "error": format!("no route: POST {normalized_path}") }),
            None,
        );
    };
    let allow = action == "allow";
    let (parts, _body) = req.into_parts();
    handle_cli_login_answer_with_state(state, id, allow, parts)
}

fn handle_cli_login_answer_with_state(
    state: &OwnedAuth,
    id: &str,
    allow: bool,
    parts: Parts,
) -> Response {
    let (auth, reissued) = match state.evaluate_gate(&parts, peer_of(&parts)) {
        GateOutcome::Allowed {
            auth,
            reissued_cookie,
        } => (auth, reissued_cookie),
        GateOutcome::Refused(response) => return response,
    };
    if !owner_or_admin(&auth) {
        return json_response(
            403,
            json!({ "error": "only the owner or an admin allows a terminal" }),
            reissued.as_deref(),
        );
    }
    let now_ms = state.now_ms();
    let result = {
        let mut cli = state.lock_cli_login();
        let mut sessions = state.lock_sessions();
        cli.answer(id, allow, now_ms, &mut sessions)
    };
    for _ in 0..result.change_count {
        broadcast_cli_login_changed();
    }
    json_response(result.status, result.body, reissued.as_deref())
}

/// `POST /api/auth/email/start` and `POST /api/auth/email/verify` (pre-gate,
/// `server/routes/email-sign-in.ts:19-68`). External SMTP / control-plane OTP delivery and
/// verification are explicitly refused with `501`.
pub async fn handle_email_sign_in(
    original: &Original,
    action: EmailSignInAction,
    req: Request,
) -> Response {
    let Some(state) = owned::auth() else {
        return original::proxy(axum::extract::State(original.clone()), req).await;
    };
    let (parts, body) = req.into_parts();
    handle_email_sign_in_with_state(state, action, parts, body).await
}

async fn handle_email_sign_in_with_state(
    state: &OwnedAuth,
    action: EmailSignInAction,
    parts: Parts,
    body: Body,
) -> Response {
    let auth_req = owner::to_auth_request(&parts.method, &parts.headers, peer_of(&parts));
    let is_json = is_json_content_type(auth_req.headers.first("content-type"));
    let source = request_source(&auth_req);
    {
        let sessions = state.lock_sessions();
        if let EmailSignInGate::Refused { status, body } = check_email_sign_in_gate(
            state.cloud_home,
            is_json,
            &state.sign_in_allow_list,
            &source,
            &sessions,
        ) {
            return json_response(status, body, None);
        }
    }
    let body = match read_json_body(body).await {
        Ok(value) => value,
        Err((status, error)) => return json_response(status, json!({ "error": error }), None),
    };
    let origin = request_origin(&auth_req);
    let smtp_configured = state
        .env
        .get("OMB_SIGNIN_SMTP_URL")
        .is_some_and(|v| !js::trim(v).is_empty());
    let decision = {
        let mut sessions = state.lock_sessions();
        check_email_sign_in_body(
            EmailSignInBodyInput {
                action,
                body: &body,
                allow_list: &state.sign_in_allow_list,
                source: &source,
                public_url: state.public_url.as_deref(),
                request_origin: origin.as_deref(),
                smtp_configured,
            },
            &mut sessions,
        )
    };
    match decision {
        EmailSignInDecision::Refused { status, body } => json_response(status, body, None),
        EmailSignInDecision::ReadyToDeliver { .. } => {
            let route = match action {
                EmailSignInAction::Start => "POST /api/auth/email/start",
                EmailSignInAction::Verify => "POST /api/auth/email/verify",
            };
            owned::not_ported(&format!(
                "{route} external email / control-plane OTP delivery"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ConnectInfo;

    fn unique_test_dir(prefix: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_state() -> (OwnedAuth, PathBuf) {
        let dir = unique_test_dir("orb-auth-test");
        let env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
        let settings = Settings::load(&dir, &env).unwrap();
        let env_id = auth_rs::load_environment_id(&dir).unwrap();
        let state = OwnedAuth::open(&dir, 9123, env_id, &settings).unwrap();
        (state, dir)
    }

    fn json_req(method: &str, uri: &str, headers: &[(&str, &str)], body: Value) -> (Parts, Body) {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:9123")
            .header("content-type", "application/json");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut req = builder.body(Body::from(body.to_string())).unwrap();
        req.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:50001".parse::<SocketAddr>().unwrap(),
        ));
        req.into_parts()
    }

    #[tokio::test]
    async fn browser_sign_in_preview_exchange_and_previous_cookie_revocation() {
        let (state, dir) = test_state();

        // First open a normal pairing and redeem into a cookie session.
        let first_pairing = state
            .lock_sessions()
            .open_pairing(OpenPairing {
                label: Some("Old browser".to_owned()),
                ..Default::default()
            })
            .unwrap();
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pair",
            &[],
            json!({ "code": first_pairing.code, "cookie": true }),
        );
        let first_resp = handle_pair_with_state(&state, parts, body).await;
        assert_eq!(first_resp.status(), StatusCode::OK);
        let first_cookie = first_resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let first_bytes = axum::body::to_bytes(first_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let first_json: Value = serde_json::from_slice(&first_bytes).unwrap();
        let first_id = first_json["session"]["id"].as_str().unwrap().to_owned();
        assert!(first_json.get("token").is_none());

        // Now open a browser: true pairing window with an owner label.
        let browser_pairing = state
            .lock_sessions()
            .open_pairing(OpenPairing {
                browser: true,
                owner: Some("Kang".to_owned()),
                ..Default::default()
            })
            .unwrap();

        // Preview succeeds without consuming the credential.
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pair",
            &[],
            json!({ "code": browser_pairing.credential, "browser": true, "preview": true }),
        );
        let preview_resp = handle_pair_with_state(&state, parts, body).await;
        assert_eq!(preview_resp.status(), StatusCode::OK);
        let preview_bytes = axum::body::to_bytes(preview_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let preview_json: Value = serde_json::from_slice(&preview_bytes).unwrap();
        assert_eq!(preview_json["owner"], "Kang");
        assert!(preview_json["expiresAt"].is_number());

        // Browser exchange with the old cookie revokes the old session and sets the new cookie.
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pair",
            &[("cookie", &first_cookie)],
            json!({ "code": browser_pairing.credential, "browser": true, "cookie": true }),
        );
        let second_resp = handle_pair_with_state(&state, parts, body).await;
        assert_eq!(second_resp.status(), StatusCode::OK);
        assert!(second_resp.headers().contains_key(header::SET_COOKIE));
        assert!(!state.lock_sessions().is_live(&first_id).unwrap());

        // Previewing the consumed link now returns 401 pairing_link_expired.
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pair",
            &[],
            json!({ "code": browser_pairing.credential, "browser": true, "preview": true }),
        );
        let expired_resp = handle_pair_with_state(&state, parts, body).await;
        assert_eq!(expired_resp.status(), StatusCode::UNAUTHORIZED);
        let expired_bytes = axum::body::to_bytes(expired_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let expired_json: Value = serde_json::from_slice(&expired_bytes).unwrap();
        assert_eq!(expired_json["code"], "pairing_link_expired");
        assert_eq!(expired_json["errorKey"], "serverError.pair.linkExpired");

        state.close();
        assert!(!dir.join("sessions.json.open").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn utc_month_and_iso_formats_epoch_and_known_date() {
        assert_eq!(
            utc_month_and_iso(0),
            ("1970-01".to_owned(), "1970-01-01T00:00:00.000Z".to_owned())
        );
        // 2026-03-01T12:34:56.789Z
        assert_eq!(
            utc_month_and_iso(1_772_368_496_789),
            ("2026-03".to_owned(), "2026-03-01T12:34:56.789Z".to_owned())
        );
    }

    #[tokio::test]
    async fn high_byte_headers_are_preserved_by_gate_and_pair_routes() {
        let (state, dir) = test_state();
        let peer_addr: SocketAddr = "127.0.0.1:50001".parse().unwrap();
        let local_peer = Some(peer_addr);

        let build_parts = |method: &str, uri: &str, raw_headers: &[(&str, &[u8])]| -> Parts {
            let mut builder = axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("host", "127.0.0.1:9123");
            for (name, bytes) in raw_headers {
                builder = builder.header(*name, HeaderValue::from_bytes(bytes).unwrap());
            }
            builder.body(()).unwrap().into_parts().0
        };

        // High-byte proxy header refuses with 403 rather than being dropped.
        let parts = build_parts("GET", "/api/auth/session", &[("x-forwarded-for", b"\xe9")]);
        match state.evaluate_gate(&parts, local_peer) {
            GateOutcome::Refused(resp) => assert_eq!(resp.status(), StatusCode::FORBIDDEN),
            GateOutcome::Allowed { .. } => panic!("high-byte X-Forwarded-For must be refused"),
        }

        // High-byte Origin refuses with 403.
        let parts = build_parts(
            "GET",
            "/api/auth/session",
            &[("origin", b"http://evil.example/\xe9")],
        );
        match state.evaluate_gate(&parts, local_peer) {
            GateOutcome::Refused(resp) => assert_eq!(resp.status(), StatusCode::FORBIDDEN),
            GateOutcome::Allowed { .. } => panic!("high-byte Origin must be refused"),
        }

        // High-byte Sec-Fetch-Site counts as a browser request (401 without session).
        let parts = build_parts("GET", "/api/auth/session", &[("sec-fetch-site", b"\xe9")]);
        match state.evaluate_gate(&parts, local_peer) {
            GateOutcome::Refused(resp) => assert_eq!(resp.status(), StatusCode::UNAUTHORIZED),
            GateOutcome::Allowed { .. } => panic!("high-byte Sec-Fetch-Site must be refused"),
        }

        // Open a cookie session and verify a high byte beside the cookie still authenticates,
        // while a high byte appended to a Bearer token is refused with 401.
        let pairing = state
            .lock_sessions()
            .open_pairing(OpenPairing::default())
            .unwrap();
        let mut req_builder = axum::http::Request::builder()
            .method("POST")
            .uri("/api/auth/pair")
            .header("host", "127.0.0.1:9123")
            .header(
                "content-type",
                HeaderValue::from_bytes(b"application/json; charset=\xe9").unwrap(),
            );
        req_builder = req_builder.header("content-type", "text/plain");
        let mut req = req_builder
            .body(Body::from(
                json!({ "code": pairing.code, "cookie": true }).to_string(),
            ))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(peer_addr));
        let (parts, body) = req.into_parts();
        let pair_resp = handle_pair_with_state(&state, parts, body).await;
        assert_eq!(pair_resp.status(), StatusCode::OK);
        let cookie_pair = pair_resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();

        let mut cookie_bytes = b"a=\xe9; ".to_vec();
        cookie_bytes.extend_from_slice(cookie_pair.as_bytes());
        let parts = build_parts("GET", "/api/auth/session", &[("cookie", &cookie_bytes)]);
        match state.evaluate_gate(&parts, local_peer) {
            GateOutcome::Allowed {
                auth: RequestAuth::Session { .. },
                ..
            } => {}
            _ => panic!("cookie beside high-byte cookie must authenticate"),
        }

        let pairing2 = state
            .lock_sessions()
            .open_pairing(OpenPairing::default())
            .unwrap();
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pair",
            &[],
            json!({ "code": pairing2.code }),
        );
        let resp2 = handle_pair_with_state(&state, parts, body).await;
        let bytes2 = axum::body::to_bytes(resp2.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let tok2 = serde_json::from_slice::<Value>(&bytes2).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut bad_bearer = format!("Bearer {tok2}").into_bytes();
        bad_bearer.push(0xe9);
        let parts = build_parts(
            "GET",
            "/api/auth/session",
            &[("authorization", &bad_bearer)],
        );
        match state.evaluate_gate(&parts, local_peer) {
            GateOutcome::Refused(resp) => assert_eq!(resp.status(), StatusCode::UNAUTHORIZED),
            GateOutcome::Allowed { .. } => panic!("bearer with trailing high byte must be 401"),
        }

        state.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_gate_paths_match_server_index_ts() {
        let hex64 = "a".repeat(64);
        let domain_check = format!("/.well-known/openmausbot/domain-check/{hex64}");
        let cli_id = "abcdefghijklmnop";

        // True pre-gate routes (without static dir)
        for (method, path) in [
            (Method::GET, "/api/health/hosted"),
            (Method::GET, "/mcp-oauth/callback"),
            (Method::POST, "/mcp-oauth/callback"),
            (Method::PUT, "/mcp-oauth/callback"),
            (Method::GET, "/.well-known/openmausbot/environment"),
            (Method::GET, domain_check.as_str()),
            (Method::POST, "/api/auth/email/start"),
            (Method::POST, "/api/auth/email/verify"),
            (Method::GET, "/api/page-files/tok/img.png"),
            (Method::POST, "/api/page-files/tok/img.png"),
            (Method::POST, "/api/auth/cli-login"),
            (Method::POST, &format!("/api/auth/cli-login/{cli_id}")),
            (Method::POST, "/api/auth/pair"),
            (Method::POST, "/api/pair"),
        ] {
            assert!(
                is_pre_gate_path(&method, path, None),
                "expected pre-gate: {method} {path}"
            );
        }

        // Gated routes that must NOT bypass resolveRequestAuth
        for (method, path) in [
            (Method::GET, "/api/mcp/oauth/callback"),
            (Method::POST, "/api/mcp/oauth/callback"),
            (Method::GET, "/api/auth/cli-login"),
            (Method::GET, &format!("/api/auth/cli-login/{cli_id}")),
            (Method::POST, &format!("/api/auth/cli-login/{cli_id}/allow")),
            (Method::POST, &format!("/api/auth/cli-login/{cli_id}/deny")),
            (Method::POST, "/api/auth/cli-login/too-short"),
            (Method::POST, "/.well-known/openmausbot/environment"),
            (Method::GET, "/api/auth/email/start"),
            (Method::GET, "/"),
            (Method::GET, "/nonexistent"),
            (Method::GET, "/api/auth/session"),
        ] {
            assert!(
                !is_pre_gate_path(&method, path, None),
                "expected gated: {method} {path}"
            );
        }

        // Static files only bypass the gate when OMB_STATIC_DIR holds a file or index.html
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let static_dir =
            std::env::temp_dir().join(format!("orb-static-test-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&static_dir).unwrap();
        assert!(!is_pre_gate_path(&Method::GET, "/pair", Some(&static_dir)));
        std::fs::write(static_dir.join("index.html"), "<html></html>").unwrap();
        assert!(is_pre_gate_path(&Method::GET, "/pair", Some(&static_dir)));
        assert!(!is_pre_gate_path(&Method::POST, "/pair", Some(&static_dir)));
        assert!(!is_pre_gate_path(
            &Method::GET,
            "/api/unknown",
            Some(&static_dir)
        ));
        let _ = std::fs::remove_dir_all(&static_dir);
    }

    fn test_state_with_clock(clock: Clock, extra_env: &[(&str, &str)]) -> (OwnedAuth, PathBuf) {
        let dir = unique_test_dir("orb-auth-clock");
        let mut env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
        for (k, v) in extra_env {
            env.insert((*k).to_owned(), (*v).to_owned());
        }
        let settings = Settings::load(&dir, &env).unwrap();
        let env_id = auth_rs::load_environment_id(&dir).unwrap();
        let state = OwnedAuth::open_with_clock(&dir, 9123, env_id, &settings, clock).unwrap();
        (state, dir)
    }

    fn plain_req(method: &str, uri: &str, headers: &[(&str, &str)]) -> Parts {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:9123");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut req = builder.body(()).unwrap();
        req.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:50001".parse::<SocketAddr>().unwrap(),
        ));
        req.into_parts().0
    }

    async fn response_json(resp: Response) -> (StatusCode, axum::http::HeaderMap, Value) {
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        (status, headers, value)
    }

    fn verify_issued_lifetime(
        created_at: f64,
        expires_at: f64,
        expected_ttl_ms: f64,
    ) -> Result<(), String> {
        let expected = created_at + expected_ttl_ms;
        if expires_at == expected {
            Ok(())
        } else {
            Err(format!(
                "issued expiresAt mismatch: got {expires_at}, expected {expected} (delta={}ms)",
                expires_at - expected
            ))
        }
    }

    fn verify_lookup_preserves_expiry(
        expected_expires_at: f64,
        observed_expires_at: f64,
    ) -> Result<(), String> {
        if observed_expires_at == expected_expires_at {
            Ok(())
        } else {
            Err(format!(
                "non-renewing lookup changed expiresAt: got {observed_expires_at}, expected {expected_expires_at} (delta={}ms)",
                observed_expires_at - expected_expires_at
            ))
        }
    }

    fn verify_renewed_lifetime(
        created_at: f64,
        renew_at: f64,
        expires_at: f64,
        ttl_ms: f64,
        max_age_ms: f64,
    ) -> Result<(), String> {
        let expected = (renew_at + ttl_ms).min(created_at + max_age_ms);
        if expires_at == expected {
            Ok(())
        } else {
            Err(format!(
                "renewed expiresAt mismatch: got {expires_at}, expected {expected} (delta={}ms)",
                expires_at - expected
            ))
        }
    }

    #[tokio::test]
    async fn admin_activity_redacts_before_and_after_on_disk_matching_original() {
        use std::sync::atomic::{AtomicU64, Ordering};

        // 2026-09-21T14:13:20.000Z -> 2026-09.ndjson
        let now = Arc::new(AtomicU64::new(1_790_000_000_000));
        let now_ref = Arc::clone(&now);
        let clock: Clock = Arc::new(move || now_ref.load(Ordering::SeqCst) as f64);
        let (state, dir) = test_state_with_clock(clock, &[]);

        // Enable admin-activity recording via a client-only pairing (`has_chat_only_access() == true`).
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pairing",
            &[],
            json!({ "scopes": ["client"], "label": "Guest Tablet" }),
        );
        let (status, _, _) =
            response_json(handle_create_pairing_with_state(&state, parts, body).await).await;
        assert_eq!(status, StatusCode::OK);

        // 1) pairing.create with ordinary label -> preserved verbatim.
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pairing",
            &[],
            json!({ "label": "Office Phone" }),
        );
        let (status, _, plain_pairing) =
            response_json(handle_create_pairing_with_state(&state, parts, body).await).await;
        assert_eq!(status, StatusCode::OK);

        // 2) pairing.create with synthetic key prefix secret -> masked in `after.label`.
        let synth_key = "sk-ant-synth0123456789abcdef";
        let secret_pairing_label = format!("Phone {synth_key}");
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pairing",
            &[],
            json!({ "label": secret_pairing_label }),
        );
        let (status, _, secret_pairing) =
            response_json(handle_create_pairing_with_state(&state, parts, body).await).await;
        assert_eq!(status, StatusCode::OK);

        // 3) pairing.create with synthetic URL secret -> URL masked with `[hidden]` before `redactSecrets`.
        let url_label = "Hook https://u:synthpw@ex.test/s/a1b2c3d4e5f6g7h8/sse?key=synthk";
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pairing",
            &[],
            json!({ "label": url_label }),
        );
        let (status, _, _) =
            response_json(handle_create_pairing_with_state(&state, parts, body).await).await;
        assert_eq!(status, StatusCode::OK);

        // Pair one ordinary session and one session with a synthetic `token=...` label, then revoke both.
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pair",
            &[],
            json!({ "code": plain_pairing["code"].as_str().unwrap(), "label": "Work Laptop" }),
        );
        let (status, _, plain_session) =
            response_json(handle_pair_with_state(&state, parts, body).await).await;
        assert_eq!(status, StatusCode::OK);
        let plain_id = plain_session["session"]["id"].as_str().unwrap().to_owned();

        let synth_assign = "token=synthvalue123456";
        let secret_session_label = format!("Runner {synth_assign}");
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pair",
            &[],
            json!({ "code": secret_pairing["code"].as_str().unwrap(), "label": secret_session_label }),
        );
        let (status, _, secret_session) =
            response_json(handle_pair_with_state(&state, parts, body).await).await;
        assert_eq!(status, StatusCode::OK);
        let secret_id = secret_session["session"]["id"].as_str().unwrap().to_owned();

        let revoke_plain_path = format!("/api/auth/sessions/{plain_id}");
        let (status, _, _) = response_json(handle_revoke_session_with_state(
            &state,
            &revoke_plain_path,
            plain_req("DELETE", &revoke_plain_path, &[]),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);

        let revoke_secret_path = format!("/api/auth/sessions/{secret_id}");
        let (status, _, _) = response_json(handle_revoke_session_with_state(
            &state,
            &revoke_secret_path,
            plain_req("DELETE", &revoke_secret_path, &[]),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);

        // Read the NDJSON file directly from disk and inspect every row.
        let log_path = dir.join("admin-activity").join("2026-09.ndjson");
        let raw = std::fs::read_to_string(&log_path).expect("admin-activity file must be written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let rows: Vec<Value> = raw
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 6);

        // Ordinary pairing label preserved.
        assert_eq!(rows[1]["action"], "pairing.create");
        assert_eq!(rows[1]["after"]["label"], "Office Phone");
        assert_eq!(rows[1]["target"]["name"], "Office Phone");

        // Synthetic key-prefix pairing label redacted in `after.label`; `target.name` matches original verbatim.
        assert_eq!(rows[2]["action"], "pairing.create");
        assert_eq!(rows[2]["after"]["label"], "Phone «redacted 28 chars»");
        assert!(!rows[2]["after"].to_string().contains(synth_key));
        assert_eq!(rows[2]["target"]["name"], secret_pairing_label);

        // Synthetic URL pairing label redacted in `after.label` via `maskUrlSecrets`.
        assert_eq!(rows[3]["action"], "pairing.create");
        assert_eq!(
            rows[3]["after"]["label"],
            "Hook https://[hidden]@ex.test/s/[hidden]/sse?key=[hidden]"
        );

        // Ordinary revoked session label preserved in `before.label`.
        assert_eq!(rows[4]["action"], "session.revoke");
        assert_eq!(rows[4]["before"]["label"], "Work Laptop");
        assert_eq!(rows[4]["target"]["name"], "Work Laptop");

        // Synthetic secret revoked session label redacted in `before.label`; `target.name` matches original verbatim.
        assert_eq!(rows[5]["action"], "session.revoke");
        assert_eq!(
            rows[5]["before"]["label"],
            "Runner token=«redacted 16 chars»"
        );
        assert!(!rows[5]["before"].to_string().contains("synthvalue123456"));
        assert_eq!(rows[5]["target"]["name"], secret_session_label);

        // Key order matches `{ ...row, actor, at }`.
        let keys: Vec<&str> = rows[5]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec!["category", "action", "target", "before", "actor", "at"]
        );

        state.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fixed_clock_session_issue_lookup_renewal_and_one_second_error_control() {
        use std::sync::atomic::{AtomicU64, Ordering};

        const DAY_MS: u64 = 86_400_000;
        const TTL_30D_MS: u64 = 30 * DAY_MS;
        const HALF_30D_MS: u64 = 15 * DAY_MS;
        const MAX_180D_MS: u64 = 180 * DAY_MS;
        const TOKEN_1H_MS: u64 = 3_600_000;
        const T0: u64 = 1_790_000_000_000;

        let clock_ms = Arc::new(AtomicU64::new(T0));
        let clock_ref = Arc::clone(&clock_ms);
        let clock: Clock = Arc::new(move || clock_ref.load(Ordering::SeqCst) as f64);
        let (state, dir) = test_state_with_clock(clock, &[]);

        // 1) Normal Bearer session issuance at T0.
        let p_bearer = state
            .lock_sessions()
            .open_pairing(OpenPairing {
                label: Some("Bearer Phone".to_owned()),
                ..Default::default()
            })
            .unwrap();
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pair",
            &[],
            json!({ "code": p_bearer.code }),
        );
        let (status, _, issued_bearer) =
            response_json(handle_pair_with_state(&state, parts, body).await).await;
        assert_eq!(status, StatusCode::OK);
        let bearer_token = issued_bearer["token"].as_str().unwrap().to_owned();
        let bearer_id = issued_bearer["session"]["id"].as_str().unwrap().to_owned();
        let bearer_created = issued_bearer["session"]["createdAt"].as_f64().unwrap();
        let bearer_expires = issued_bearer["session"]["expiresAt"].as_f64().unwrap();
        assert_eq!(bearer_created, T0 as f64);
        verify_issued_lifetime(bearer_created, bearer_expires, TTL_30D_MS as f64).unwrap();

        // 2) Normal Cookie session issuance at T0.
        let p_cookie = state
            .lock_sessions()
            .open_pairing(OpenPairing {
                label: Some("Browser Tab".to_owned()),
                ..Default::default()
            })
            .unwrap();
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pair",
            &[],
            json!({ "code": p_cookie.code, "cookie": true }),
        );
        let (status, headers, issued_cookie) =
            response_json(handle_pair_with_state(&state, parts, body).await).await;
        assert_eq!(status, StatusCode::OK);
        let cookie_set = headers
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(cookie_set.contains("Max-Age=2592000"));
        let cookie_pair = cookie_set.split(';').next().unwrap().to_owned();
        let cookie_created = issued_cookie["session"]["createdAt"].as_f64().unwrap();
        let cookie_expires = issued_cookie["session"]["expiresAt"].as_f64().unwrap();
        assert_eq!(cookie_created, T0 as f64);
        verify_issued_lifetime(cookie_created, cookie_expires, TTL_30D_MS as f64).unwrap();

        // 3) Companion `/api/pair` issuance at T0.
        let p_comp = state
            .lock_sessions()
            .open_pairing(OpenPairing::default())
            .unwrap();
        let (parts, body) = json_req(
            "POST",
            "/api/pair",
            &[],
            json!({ "credential": p_comp.credential, "deviceName": "Companion App" }),
        );
        let (status, _, issued_comp) =
            response_json(handle_companion_pair_with_state(&state, parts, body).await).await;
        assert_eq!(status, StatusCode::OK);
        let comp_id = issued_comp["device"]["id"].as_str().unwrap().to_owned();
        assert_eq!(
            issued_comp["device"]["createdAt"].as_f64().unwrap(),
            T0 as f64
        );

        // 4) Non-renewing access token (`tokenTtlMs = 1h`) issuance at T0.
        let p_tok = state
            .lock_sessions()
            .open_pairing(OpenPairing {
                label: Some("CI Token".to_owned()),
                token_ttl_ms: Some(TOKEN_1H_MS as f64),
                ..Default::default()
            })
            .unwrap();
        let (parts, body) = json_req("POST", "/api/auth/pair", &[], json!({ "code": p_tok.code }));
        let (status, _, issued_tok) =
            response_json(handle_pair_with_state(&state, parts, body).await).await;
        assert_eq!(status, StatusCode::OK);
        let tok_bearer = issued_tok["token"].as_str().unwrap().to_owned();
        let tok_created = issued_tok["session"]["createdAt"].as_f64().unwrap();
        let tok_expires = issued_tok["session"]["expiresAt"].as_f64().unwrap();
        assert_eq!(tok_created, T0 as f64);
        verify_issued_lifetime(tok_created, tok_expires, TOKEN_1H_MS as f64).unwrap();

        // 5) Non-renewing lookups across wall-clock rounding boundaries (18ms, 500ms, 10s, 1h - 1s,
        //    15d - 1ms): `expiresAt` must stay bit-for-bit identical to the issuance `expiresAt`.
        let bearer_hdr = format!("Bearer {bearer_token}");
        let tok_hdr = format!("Bearer {tok_bearer}");
        for offset_ms in [18_u64, 500, 10_000, TOKEN_1H_MS - 1_000, HALF_30D_MS - 1] {
            clock_ms.store(T0 + offset_ms, Ordering::SeqCst);

            let (status, _, sess_json) = response_json(handle_session_with_state(
                &state,
                plain_req(
                    "GET",
                    "/api/auth/session",
                    &[("authorization", &bearer_hdr)],
                ),
            ))
            .await;
            assert_eq!(status, StatusCode::OK);
            verify_lookup_preserves_expiry(
                bearer_expires,
                sess_json["expiresAt"].as_f64().unwrap(),
            )
            .unwrap();

            let (status, cookie_hdrs, cookie_sess_json) = response_json(handle_session_with_state(
                &state,
                plain_req("GET", "/api/auth/session", &[("cookie", &cookie_pair)]),
            ))
            .await;
            assert_eq!(status, StatusCode::OK);
            verify_lookup_preserves_expiry(
                cookie_expires,
                cookie_sess_json["expiresAt"].as_f64().unwrap(),
            )
            .unwrap();
            let expected_max_age = ((TTL_30D_MS - offset_ms) / 1_000).max(1);
            let set_cookie = cookie_hdrs
                .get(header::SET_COOKIE)
                .unwrap()
                .to_str()
                .unwrap();
            assert!(
                set_cookie.contains(&format!("Max-Age={expected_max_age}")),
                "offset={offset_ms}: {set_cookie}"
            );

            // Access token past half-life (1s before expiry) must NOT renew; after 1h it returns 401.
            let (tok_status, _, tok_lookup) = response_json(handle_session_with_state(
                &state,
                plain_req("GET", "/api/auth/session", &[("authorization", &tok_hdr)]),
            ))
            .await;
            if offset_ms < TOKEN_1H_MS {
                assert_eq!(tok_status, StatusCode::OK);
                verify_lookup_preserves_expiry(
                    tok_expires,
                    tok_lookup["expiresAt"].as_f64().unwrap(),
                )
                .unwrap();
            } else {
                assert_eq!(tok_status, StatusCode::UNAUTHORIZED);
            }

            let (status, _, list_json) = response_json(handle_list_sessions_with_state(
                &state,
                plain_req("GET", "/api/auth/sessions", &[]),
            ))
            .await;
            assert_eq!(status, StatusCode::OK);
            let sessions = list_json["sessions"].as_array().unwrap();
            let listed_bearer = sessions
                .iter()
                .find(|s| s["id"].as_str() == Some(bearer_id.as_str()))
                .unwrap();
            verify_lookup_preserves_expiry(
                bearer_expires,
                listed_bearer["expiresAt"].as_f64().unwrap(),
            )
            .unwrap();
            let listed_comp = sessions
                .iter()
                .find(|s| s["id"].as_str() == Some(comp_id.as_str()))
                .unwrap();
            verify_issued_lifetime(
                T0 as f64,
                listed_comp["expiresAt"].as_f64().unwrap(),
                TTL_30D_MS as f64,
            )
            .unwrap();
        }

        // 6) Exact half-life renewal at T2 = T0 + 15d: `expiresAt == T2 + 30d`.
        let t2 = T0 + HALF_30D_MS;
        clock_ms.store(t2, Ordering::SeqCst);
        let (status, _, renewed_bearer) = response_json(handle_session_with_state(
            &state,
            plain_req(
                "GET",
                "/api/auth/session",
                &[("authorization", &bearer_hdr)],
            ),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        let renewed_expires = renewed_bearer["expiresAt"].as_f64().unwrap();
        verify_renewed_lifetime(
            bearer_created,
            t2 as f64,
            renewed_expires,
            TTL_30D_MS as f64,
            MAX_180D_MS as f64,
        )
        .unwrap();

        let (status, renewed_cookie_hdrs, renewed_cookie) =
            response_json(handle_session_with_state(
                &state,
                plain_req("GET", "/api/auth/session", &[("cookie", &cookie_pair)]),
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        verify_renewed_lifetime(
            cookie_created,
            t2 as f64,
            renewed_cookie["expiresAt"].as_f64().unwrap(),
            TTL_30D_MS as f64,
            MAX_180D_MS as f64,
        )
        .unwrap();
        assert!(
            renewed_cookie_hdrs
                .get(header::SET_COOKIE)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("Max-Age=2592000")
        );

        // Subsequent non-renewing lookup at T2 + 5s preserves the renewed `expiresAt` exactly.
        clock_ms.store(t2 + 5_000, Ordering::SeqCst);
        let (status, _, list_after_renew) = response_json(handle_list_sessions_with_state(
            &state,
            plain_req("GET", "/api/auth/sessions", &[]),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        let listed_renewed = list_after_renew["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"].as_str() == Some(bearer_id.as_str()))
            .unwrap();
        assert_eq!(listed_renewed["createdAt"].as_f64().unwrap(), T0 as f64);
        assert_eq!(listed_renewed["lastSeenAt"].as_f64().unwrap(), t2 as f64);
        verify_lookup_preserves_expiry(
            renewed_expires,
            listed_renewed["expiresAt"].as_f64().unwrap(),
        )
        .unwrap();

        // 7) Max-age cap (`OMB_SESSION_TTL_DAYS=30`, `OMB_SESSION_MAX_DAYS=40`) + expiry boundary.
        let cap_clock_ms = Arc::new(AtomicU64::new(T0));
        let cap_ref = Arc::clone(&cap_clock_ms);
        let cap_clock: Clock = Arc::new(move || cap_ref.load(Ordering::SeqCst) as f64);
        let (cap_state, cap_dir) = test_state_with_clock(
            cap_clock,
            &[
                ("OMB_SESSION_TTL_DAYS", "30"),
                ("OMB_SESSION_MAX_DAYS", "40"),
            ],
        );
        let p_cap = cap_state
            .lock_sessions()
            .open_pairing(OpenPairing::default())
            .unwrap();
        let (parts, body) = json_req("POST", "/api/auth/pair", &[], json!({ "code": p_cap.code }));
        let (_, _, cap_issued) =
            response_json(handle_pair_with_state(&cap_state, parts, body).await).await;
        let cap_hdr = format!("Bearer {}", cap_issued["token"].as_str().unwrap());
        let cap_created = cap_issued["session"]["createdAt"].as_f64().unwrap();
        verify_issued_lifetime(
            cap_created,
            cap_issued["session"]["expiresAt"].as_f64().unwrap(),
            TTL_30D_MS as f64,
        )
        .unwrap();

        // Renewal at T0 + 15d caps at createdAt + 40d (not T0 + 45d).
        cap_clock_ms.store(T0 + HALF_30D_MS, Ordering::SeqCst);
        let (status, _, cap_renewed) = response_json(handle_session_with_state(
            &cap_state,
            plain_req("GET", "/api/auth/session", &[("authorization", &cap_hdr)]),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        let cap_expires = cap_renewed["expiresAt"].as_f64().unwrap();
        verify_renewed_lifetime(
            cap_created,
            (T0 + HALF_30D_MS) as f64,
            cap_expires,
            TTL_30D_MS as f64,
            (40 * DAY_MS) as f64,
        )
        .unwrap();
        assert_eq!(cap_expires, (T0 + 40 * DAY_MS) as f64);

        // Alive at `expiresAt - 1`, rejected with 401 at `expiresAt`.
        cap_clock_ms.store(T0 + 40 * DAY_MS - 1, Ordering::SeqCst);
        let (status, _, alive_at_edge) = response_json(handle_session_with_state(
            &cap_state,
            plain_req("GET", "/api/auth/session", &[("authorization", &cap_hdr)]),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        verify_lookup_preserves_expiry(cap_expires, alive_at_edge["expiresAt"].as_f64().unwrap())
            .unwrap();

        cap_clock_ms.store(T0 + 40 * DAY_MS, Ordering::SeqCst);
        let (status, _, _) = response_json(handle_session_with_state(
            &cap_state,
            plain_req("GET", "/api/auth/session", &[("authorization", &cap_hdr)]),
        ))
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // 7b) Explicit revocation after renewal removes the session from lookup and listing.
        let revoke_path = format!("/api/auth/sessions/{bearer_id}");
        let (status, _, _) = response_json(handle_revoke_session_with_state(
            &state,
            &revoke_path,
            plain_req("DELETE", &revoke_path, &[]),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = response_json(handle_session_with_state(
            &state,
            plain_req(
                "GET",
                "/api/auth/session",
                &[("authorization", &bearer_hdr)],
            ),
        ))
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, list_after_revoke) = response_json(handle_list_sessions_with_state(
            &state,
            plain_req("GET", "/api/auth/sessions", &[]),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            list_after_revoke["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["id"].as_str() != Some(bearer_id.as_str()))
        );

        // 8) Control: ±1 second (±1_000 ms) lifetime errors must fail issuance, lookup, and renewal checks.
        for shift_ms in [-1_000.0_f64, 1_000.0_f64] {
            assert!(
                verify_issued_lifetime(
                    bearer_created,
                    bearer_expires + shift_ms,
                    TTL_30D_MS as f64,
                )
                .is_err(),
                "1s issuance shift {shift_ms} must be caught"
            );
            assert!(
                verify_lookup_preserves_expiry(bearer_expires, bearer_expires + shift_ms).is_err(),
                "1s lookup shift {shift_ms} must be caught"
            );
            assert!(
                verify_renewed_lifetime(
                    bearer_created,
                    t2 as f64,
                    renewed_expires + shift_ms,
                    TTL_30D_MS as f64,
                    MAX_180D_MS as f64,
                )
                .is_err(),
                "1s renewal shift {shift_ms} must be caught"
            );
        }

        cap_state.close();
        state.close();
        let _ = std::fs::remove_dir_all(&cap_dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn message_sender_matches_original_for_loopback_admin_client_token_and_blank_label() {
        let dir = unique_test_dir("orb-message-sender");
        let env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
        let settings = Settings::load(&dir, &env).unwrap();
        let env_id = auth_rs::load_environment_id(&dir).unwrap();
        let state = OwnedAuth::open(&dir, 9123, env_id.clone(), &settings).unwrap();

        let loopback = RequestAuth::Loopback {
            scopes: vec![Scope::Admin, Scope::Client],
            trust: Some(LoopbackTrust::Owner),
            companion_device: None,
        };
        assert_eq!(state.message_sender(&loopback), None);

        let issue =
            |auth_state: &OwnedAuth, scopes: Vec<Scope>, label: &str, token_ttl_ms: Option<f64>| {
                let mut reg = auth_state.lock_sessions();
                let pairing = reg
                    .open_pairing(OpenPairing {
                        label: Some(label.to_owned()),
                        scopes: Some(scopes),
                        token_ttl_ms,
                        ..Default::default()
                    })
                    .unwrap();
                let token = match reg
                    .exchange(&auth_rs::Exchange {
                        code: pairing.code,
                        label: label.to_owned(),
                        source: "127.0.0.1".to_owned(),
                        ..Default::default()
                    })
                    .unwrap()
                {
                    auth_rs::ExchangeResult::Opened { token, .. } => token,
                    _ => panic!("expected opened session"),
                };
                let record = reg.authenticate(Some(&token)).unwrap().unwrap();
                let id = record.id.clone();
                let auth = RequestAuth::Session {
                    scopes: record.scopes.clone(),
                    session: Box::new(record),
                    via: AuthVia::Bearer,
                };
                (id, auth)
            };

        let (admin_id, admin_auth) = issue(
            &state,
            vec![Scope::Admin, Scope::Client],
            "Admin Laptop",
            None,
        );
        let expected_admin_key = auth_rs::person_key(&admin_id, None);
        assert_eq!(
            serde_json::to_string(&state.message_sender(&admin_auth).unwrap()).unwrap(),
            format!(r#"{{"name":"Admin Laptop","id":"{expected_admin_key}"}}"#)
        );

        let (client_id, client_auth) = issue(&state, vec![Scope::Client], "Guest Phone", None);
        let expected_client_key = auth_rs::person_key(&client_id, None);
        assert_eq!(
            serde_json::to_string(&state.message_sender(&client_auth).unwrap()).unwrap(),
            format!(r#"{{"name":"Guest Phone","id":"{expected_client_key}"}}"#)
        );

        let (token_id, token_auth) = issue(
            &state,
            vec![Scope::Admin, Scope::Client],
            "CI Script",
            Some(3_600_000.0),
        );
        let expected_token_key = auth_rs::person_key(&token_id, None);
        assert_eq!(
            serde_json::to_string(&state.message_sender(&token_auth).unwrap()).unwrap(),
            format!(r#"{{"name":"CI Script","id":"{expected_token_key}"}}"#)
        );

        // Blank session label with no email and no profile name produces `None`.
        let mut blank_auth = client_auth.clone();
        if let RequestAuth::Session { session, .. } = &mut blank_auth {
            session.label = "   ".to_owned();
        }
        assert_eq!(state.message_sender(&blank_auth), None);
        state.close();

        // With `profile.name` configured, admin browser/device sessions use `profile.name`,
        // while `client` sessions and script `token` sessions keep their own label.
        std::fs::write(
            dir.join("config.json"),
            r#"{"profile":{"name":"Ada Lovelace","email":"ada@example.test"}}"#,
        )
        .unwrap();
        let settings_profile = Settings::load(&dir, &env).unwrap();
        let state_profile = OwnedAuth::open(&dir, 9123, env_id, &settings_profile).unwrap();
        assert_eq!(
            serde_json::to_string(&state_profile.message_sender(&admin_auth).unwrap()).unwrap(),
            format!(r#"{{"name":"Ada Lovelace","id":"{expected_admin_key}"}}"#)
        );
        assert_eq!(
            serde_json::to_string(&state_profile.message_sender(&client_auth).unwrap()).unwrap(),
            format!(r#"{{"name":"Guest Phone","id":"{expected_client_key}"}}"#)
        );
        assert_eq!(
            serde_json::to_string(&state_profile.message_sender(&token_auth).unwrap()).unwrap(),
            format!(r#"{{"name":"CI Script","id":"{expected_token_key}"}}"#)
        );
        state_profile.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cli_login_and_email_sign_in_http_flows_enforce_auth_and_501_boundaries() {
        let (mut state, dir) = test_state();
        let verifier = "synthetic-http-cli-verifier-0123456789abcdef";
        let vh = auth_rs::cli_login_verifier_hash(verifier);

        // Issue a paired admin cookie session and a paired client bearer session for gate tests.
        let (admin_token, admin_cookie) = {
            let mut sessions = state.lock_sessions();
            let opened = sessions
                .open_pairing(OpenPairing {
                    scopes: Some(vec![Scope::Admin, Scope::Client]),
                    label: Some("Admin Browser".into()),
                    browser: true,
                    ..Default::default()
                })
                .unwrap();
            let ExchangeResult::Opened { token, .. } = sessions
                .exchange(&Exchange {
                    code: opened.credential,
                    label: "Admin Browser".into(),
                    source: "198.51.100.10".into(),
                    fallback_label: None,
                    attempt_id: None,
                    browser: true,
                })
                .unwrap()
            else {
                panic!("expected opened admin browser session");
            };
            let cookie = format!("{}={token}", state.session_cookie);
            (token, cookie)
        };
        let _ = admin_token;
        let client_token = {
            let mut sessions = state.lock_sessions();
            let opened = sessions
                .open_pairing(OpenPairing {
                    scopes: Some(vec![Scope::Client]),
                    label: Some("Client Phone".into()),
                    ..Default::default()
                })
                .unwrap();
            let ExchangeResult::Opened { token, .. } = sessions
                .exchange(&Exchange {
                    code: opened.credential,
                    label: "Client Phone".into(),
                    source: "198.51.100.11".into(),
                    fallback_label: None,
                    attempt_id: None,
                    browser: false,
                })
                .unwrap()
            else {
                panic!("expected opened client session");
            };
            token
        };

        // 1. Pre-gate CLI login start refuses browser headers with 403 and non-JSON with 415.
        let (parts, body) = json_req(
            "POST",
            "/api/auth/cli-login",
            &[("sec-fetch-site", "same-origin")],
            json!({ "verifierHash": vh }),
        );
        let resp = handle_cli_login_start_with_state(&state, parts, body).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 2. Service-trust loopback refuses local CLI start with 403, while remote proxied start succeeds.
        state.loopback.trust = LoopbackTrust::Service;
        let (parts, body) = json_req(
            "POST",
            "/api/auth/cli-login",
            &[],
            json!({ "verifierHash": vh }),
        );
        let resp = handle_cli_login_start_with_state(&state, parts, body).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        state.loopback.trust = LoopbackTrust::Owner;

        // 3. Start a valid CLI login request -> 201
        let (parts, body) = json_req(
            "POST",
            "/api/auth/cli-login",
            &[],
            json!({ "verifierHash": vh, "label": "Dev Shell", "scope": "client" }),
        );
        let resp = handle_cli_login_start_with_state(&state, parts, body).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let started: Value = serde_json::from_slice(&raw).unwrap();
        let login_id = started["id"].as_str().unwrap().to_owned();

        // 4. Paired client is refused 403 at gate on GET /api/auth/cli-login and POST .../allow
        let auth_hdr = format!("Bearer {client_token}");
        let (parts, _) = json_req(
            "GET",
            "/api/auth/cli-login",
            &[("authorization", &auth_hdr)],
            json!({}),
        );
        let resp = handle_cli_login_list_with_state(&state, parts);
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let (parts, _) = json_req(
            "POST",
            &format!("/api/auth/cli-login/{login_id}/allow"),
            &[("authorization", &auth_hdr)],
            json!({}),
        );
        let resp = handle_cli_login_answer_with_state(&state, &login_id, true, parts);
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 5. Paired admin browser cookie lists waiting request and receives sliding Set-Cookie!
        let (parts, _) = json_req(
            "GET",
            "/api/auth/cli-login",
            &[
                ("cookie", &admin_cookie),
                ("origin", "http://127.0.0.1:9123"),
            ],
            json!({}),
        );
        let resp = handle_cli_login_list_with_state(&state, parts);
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().contains_key(header::SET_COOKIE));
        let list_raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let list_json: Value = serde_json::from_slice(&list_raw).unwrap();
        assert_eq!(list_json["requests"].as_array().unwrap().len(), 1);
        assert_eq!(list_json["requests"][0]["id"], login_id);

        // 6. Paired admin browser cookie approves -> 200 with Set-Cookie; terminal polls -> 200 once then 404 gone.
        let (parts, _) = json_req(
            "POST",
            &format!("/api/auth/cli-login/{login_id}/allow"),
            &[
                ("cookie", &admin_cookie),
                ("origin", "http://127.0.0.1:9123"),
            ],
            json!({}),
        );
        let resp = handle_cli_login_answer_with_state(&state, &login_id, true, parts);
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().contains_key(header::SET_COOKIE));

        let (parts, body) = json_req(
            "POST",
            &format!("/api/auth/cli-login/{login_id}"),
            &[],
            json!({ "verifier": verifier }),
        );
        let resp = handle_cli_login_poll_with_state(&state, &login_id, parts, body).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let poll_raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let poll_json: Value = serde_json::from_slice(&poll_raw).unwrap();
        assert_eq!(poll_json["state"], "allowed");
        assert!(
            poll_json["token"]
                .as_str()
                .unwrap()
                .starts_with("omb_sess_")
        );
        assert_eq!(poll_json["session"]["scopes"], json!(["client"]));

        // Second poll is single-use -> 404 gone
        let (parts, body) = json_req(
            "POST",
            &format!("/api/auth/cli-login/{login_id}"),
            &[],
            json!({ "verifier": verifier }),
        );
        let resp = handle_cli_login_poll_with_state(&state, &login_id, parts, body).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // 7. Email sign-in pre-gate refusals (empty allow-list -> 404; populated allow-list -> 400/403/501)
        let (parts, body) = json_req("POST", "/api/auth/email/start", &[], json!({}));
        let resp =
            handle_email_sign_in_with_state(&state, EmailSignInAction::Start, parts, body).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        state.sign_in_allow_list = SignInAllowList {
            admins: vec!["owner@example.test".into()],
            members: vec![],
        };
        let (parts, body) = json_req(
            "POST",
            "/api/auth/email/start",
            &[],
            json!({ "email": "owner@example.test" }),
        );
        let resp =
            handle_email_sign_in_with_state(&state, EmailSignInAction::Start, parts, body).await;
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);

        let (parts, body) = json_req(
            "POST",
            "/api/auth/email/verify",
            &[],
            json!({ "email": "owner@example.test", "code": "1234-5678" }),
        );
        let resp =
            handle_email_sign_in_with_state(&state, EmailSignInAction::Verify, parts, body).await;
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);

        let (parts, body) = json_req(
            "POST",
            "/api/auth/email/verify",
            &[],
            json!({ "email": "owner@example.test", "code": "bad" }),
        );
        let resp =
            handle_email_sign_in_with_state(&state, EmailSignInAction::Verify, parts, body).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        state.cloud_home = true;
        let (parts, body) = json_req("POST", "/api/auth/email/start", &[], json!({}));
        let resp =
            handle_email_sign_in_with_state(&state, EmailSignInAction::Start, parts, body).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        state.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn health_route_handles_public_owner_and_paired_sessions() {
        let dir = unique_test_dir("orb-auth-health");
        let now_ms = 1_780_000_000_000.0;
        let clock: Clock = Arc::new(move || now_ms);
        let env = HashMap::from([("OMB_PORT".to_owned(), "8799".to_owned())]);
        let settings = Settings::load(&dir, &env).unwrap();
        let env_id = auth_rs::load_environment_id(&dir).unwrap();
        let mut state = OwnedAuth::open_with_clock(&dir, 8799, env_id, &settings, clock).unwrap();
        state.env.remove("OMB_APP_VERSION");
        state.static_dir = None;

        let doctor = doctor_rs::DoctorSummary {
            at: json!("2026-12-03T12:00:00.000Z"),
            version: json!("0.1.177"),
            checked: json!(9),
            fixed: json!(["secret-modes"]),
            problems: json!([]),
            this_start: false,
        };

        // 1. Unauthenticated (proxied loopback) -> {"app":"openmausbot"} only.
        let (parts, _) = json_req(
            "GET",
            "/api/health",
            &[("x-forwarded-for", "203.0.113.10")],
            Value::Null,
        );
        let resp = handle_health_with_state(&state, &parts, Some(&doctor));
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!resp.headers().contains_key(header::SET_COOKIE));
        let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(raw.to_vec()).unwrap(),
            r#"{"app":"openmausbot"}"#
        );

        // 2. Owner loopback -> full health payload in exact key order with doctor.
        let (parts, _) = json_req("GET", "/api/health", &[], Value::Null);
        let resp = handle_health_with_state(&state, &parts, Some(&doctor));
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!resp.headers().contains_key(header::SET_COOKIE));
        let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(raw.to_vec()).unwrap();
        let expected = format!(
            r#"{{"app":"openmausbot","version":"0.1.177","pid":{},"static":false,"capabilities":{{"guardedMessages":1,"guardedRequests":1,"guardedFullAccess":1,"guardedOnBehalfOf":1}},"box":"off","doctor":{{"at":"2026-12-03T12:00:00.000Z","version":"0.1.177","checked":9,"fixed":["secret-modes"],"problems":[],"thisStart":false}}}}"#,
            std::process::id()
        );
        assert_eq!(text, expected);

        // 3. Paired admin (Bearer) & paired client (Cookie -> re-issues Set-Cookie).
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pairing",
            &[],
            json!({ "scopes": ["client", "admin"], "label": "Health Admin" }),
        );
        let resp = handle_create_pairing_with_state(&state, parts, body).await;
        let code = serde_json::from_slice::<Value>(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned();
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pair",
            &[],
            json!({ "code": code, "label": "Health Admin" }),
        );
        let resp = handle_pair_with_state(&state, parts, body).await;
        let admin_token = serde_json::from_slice::<Value>(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();

        let (parts, _) = json_req(
            "GET",
            "/api/health",
            &[("authorization", &format!("Bearer {admin_token}"))],
            Value::Null,
        );
        let resp = handle_health_with_state(&state, &parts, Some(&doctor));
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!resp.headers().contains_key(header::SET_COOKIE));
        let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(String::from_utf8(raw.to_vec()).unwrap(), expected);

        let (parts, body) = json_req(
            "POST",
            "/api/auth/pairing",
            &[],
            json!({ "scopes": ["client"], "label": "Health Client" }),
        );
        let resp = handle_create_pairing_with_state(&state, parts, body).await;
        let code = serde_json::from_slice::<Value>(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap()["code"]
            .as_str()
            .unwrap()
            .to_owned();
        let (parts, body) = json_req(
            "POST",
            "/api/auth/pair",
            &[],
            json!({ "code": code, "cookie": true, "label": "Health Client" }),
        );
        let resp = handle_pair_with_state(&state, parts, body).await;
        let cookie_pair = resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();

        let (parts, _) = json_req(
            "GET",
            "/api/health",
            &[("cookie", &cookie_pair)],
            Value::Null,
        );
        let resp = handle_health_with_state(&state, &parts, None);
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().contains_key(header::SET_COOKIE));
        let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&raw).unwrap();
        assert!(parsed.get("doctor").is_none());
        assert_eq!(parsed["box"], "off");

        // 4. Invalid OMB_APP_VERSION omits version; static_dir sets static: true.
        state.env.insert("OMB_APP_VERSION".into(), "dev".into());
        state.static_dir = Some(dir.clone());
        let (parts, _) = json_req("GET", "/api/health", &[], Value::Null);
        let resp = handle_health_with_state(&state, &parts, None);
        let parsed: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(parsed.get("version").is_none());
        assert_eq!(parsed["static"], true);

        state
            .env
            .insert("OMB_APP_VERSION".into(), " 0.2.0-rc.1 ".into());
        let (parts, _) = json_req("GET", "/api/health", &[], Value::Null);
        let resp = handle_health_with_state(&state, &parts, None);
        let parsed: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(parsed["version"], "0.2.0-rc.1");

        state.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
