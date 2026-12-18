//! Request authentication of OpenMausBot v0.1.177 (f02fb41, `server/request-auth.ts`) in Rust.
//!
//! Loopback requests (`Host` and `Origin` both loopback) or paired sessions (bearer, cookie, stream
//! ticket); a session swaps the loopback rule for same-origin (CSRF) and a scope check. Browsers
//! never get loopback trust unless explicitly enabled in source development mode.

pub mod allow;
pub mod body;
pub mod headers;

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, RwLock};

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};
use url::Url;

use crate::companion::{deny_reason as companion_denial, is_companion_notice};
use crate::js;
use crate::record::{SCOPES, Scope, SessionRecord, scopes_value};
use crate::sessions::SessionError;
use crate::sessions::SessionRegistry;

pub use allow::{
    CLIENT_ALLOW, ClientRule, Feature, Features, SERVICE_ALLOW, ServiceRule, required_scope,
    service_allowed,
};
pub use body::{
    BOT_PROFILE_PATCH_FIELDS, BotAccessLevel, admin_only_bot_setting, bot_profile_settings,
    client_bot_patch_violation, client_group_patch_violation, member_bot_create_violation,
    member_bot_patch_violation,
};
pub use headers::{
    HeaderValue, NodeHeaders, PeerSocket, Request, fold_node_headers, parse_request_url,
    parse_request_url_with_base,
};

/// `TEAM_LEFT_REFUSAL` (`shared/cloud-hints.ts` / `packages/phone-protocol/src/cloud-hints.ts`).
pub const TEAM_LEFT_REFUSAL: &str = "unauthorized: you are no longer in this team";

/// `BROWSER_SIGN_IN`.
pub const BROWSER_SIGN_IN: &str = "unauthorized: this browser is not signed in. Open the sign-in link that openmausbot serve or openmausbot pair prints on this computer, or pair it with a code from Settings → Phone & devices";

/// Every header a reverse proxy uses to name its client, so one that sets only `X-Real-IP` is still
/// not loopback.
pub const PROXY_HEADERS: [&str; 8] = [
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-host",
    "forwarded",
    "x-real-ip",
    "cf-connecting-ip",
    "true-client-ip",
    "x-client-ip",
];

const LOCAL_BROWSER_TRUST: &str = "OMB_DEV_TRUST_LOCAL_BROWSER";
const CLI_OWNER_HEADER: &str = "x-openmausbot-cli-owner";
const DESKTOP_OWNER_HEADER: &str = "x-openmausbot-desktop-owner";

const LOOPBACK_SCOPES: [Scope; 2] = SCOPES;
const SERVICE_SCOPES: [Scope; 1] = [Scope::Client];

/// `owner`: the machine's owner. `service`: a shared server where every bot's shell is a loopback
/// caller too, so loopback without a session may reach only [`SERVICE_ALLOW`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LoopbackTrust {
    Owner,
    Service,
}

impl LoopbackTrust {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Service => "service",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "owner" => Some(Self::Owner),
            "service" => Some(Self::Service),
            _ => None,
        }
    }
}

/// How a session credential was presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AuthVia {
    Bearer,
    Cookie,
    Ticket,
}

impl AuthVia {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::Cookie => "cookie",
            Self::Ticket => "ticket",
        }
    }
}

/// `RequestAuth`.
#[derive(Clone, Debug, PartialEq)]
pub enum RequestAuth {
    Loopback {
        scopes: Vec<Scope>,
        trust: Option<LoopbackTrust>,
        /// Set only on the verified companion-token path: the sidecar's id for the phone that
        /// authenticated.
        companion_device: Option<String>,
    },
    Session {
        session: Box<SessionRecord>,
        via: AuthVia,
        scopes: Vec<Scope>,
    },
}

impl RequestAuth {
    pub fn scopes(&self) -> &[Scope] {
        match self {
            Self::Loopback { scopes, .. } | Self::Session { scopes, .. } => scopes,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        match self {
            Self::Loopback {
                scopes,
                trust,
                companion_device,
            } => {
                out.insert("kind".to_owned(), Value::from("loopback"));
                out.insert("scopes".to_owned(), scopes_value(scopes));
                if let Some(trust) = trust {
                    out.insert("trust".to_owned(), Value::from(trust.as_str()));
                }
                if let Some(device) = companion_device {
                    out.insert("companionDevice".to_owned(), Value::from(device.clone()));
                }
            }
            Self::Session {
                session,
                via,
                scopes,
            } => {
                out.insert("kind".to_owned(), Value::from("session"));
                out.insert("session".to_owned(), session.to_value());
                out.insert("via".to_owned(), Value::from(via.as_str()));
                out.insert("scopes".to_owned(), scopes_value(scopes));
            }
        }
        Value::Object(out)
    }
}

/// `RequestAuthResult`.
#[derive(Clone, Debug, PartialEq)]
pub struct RequestAuthResult {
    pub auth: Option<RequestAuth>,
    pub status: u16,
    pub error: String,
}

impl RequestAuthResult {
    fn deny(status: u16, error: impl Into<String>) -> Self {
        Self {
            auth: None,
            status,
            error: error.into(),
        }
    }

    fn allow(auth: RequestAuth) -> Self {
        Self {
            auth: Some(auth),
            status: 401,
            error: String::new(),
        }
    }

    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert(
            "auth".to_owned(),
            self.auth
                .as_ref()
                .map_or(Value::Null, RequestAuth::to_value),
        );
        out.insert("status".to_owned(), Value::from(self.status));
        out.insert("error".to_owned(), Value::from(self.error.clone()));
        Value::Object(out)
    }
}

/// `ownerOrAdmin(auth)`: owner-trust loopback (the desktop app) or an admin-scoped session; never
/// service-trust loopback or a guest.
pub fn owner_or_admin(auth: &RequestAuth) -> bool {
    match auth {
        RequestAuth::Loopback { trust, .. } => *trust != Some(LoopbackTrust::Service),
        RequestAuth::Session { scopes, .. } => scopes.contains(&Scope::Admin),
    }
}

/// Input to [`resolve_loopback_trust`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoopbackTrustInput {
    pub env: HashMap<String, String>,
    pub desktop_managed: bool,
    pub hosted_workspace: bool,
    pub cloud_home: bool,
    pub from_source: bool,
}

/// Result of [`resolve_loopback_trust`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopbackTrustResolution {
    pub trust: LoopbackTrust,
    pub reason: String,
    pub warning: Option<String>,
    pub local_browsers: bool,
}

impl LoopbackTrustResolution {
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("trust".to_owned(), Value::from(self.trust.as_str()));
        out.insert("reason".to_owned(), Value::from(self.reason.clone()));
        if let Some(warning) = &self.warning {
            out.insert("warning".to_owned(), Value::from(warning.clone()));
        }
        out.insert("localBrowsers".to_owned(), Value::Bool(self.local_browsers));
        Value::Object(out)
    }
}

fn loopback_trust(input: &LoopbackTrustInput) -> (LoopbackTrust, &'static str, Option<String>) {
    let raw = input.env.get("OMB_LOOPBACK_TRUST").map(String::as_str);
    let requested = raw.map(|text| js::trim(text).to_lowercase());
    if input.cloud_home {
        let warning = (raw.is_some() && requested.as_deref() != Some("service")).then(|| {
            "OMB_LOOPBACK_TRUST is ignored on a MausBot Cloud home: a local request is always a service".to_owned()
        });
        return (LoopbackTrust::Service, "MausBot Cloud home", warning);
    }
    if input.desktop_managed {
        let warning = raw.map(|_| "OMB_LOOPBACK_TRUST is ignored in the desktop app".to_owned());
        return (LoopbackTrust::Owner, "desktop app", warning);
    }
    if matches!(requested.as_deref(), Some("owner" | "service")) {
        let trust = if requested.as_deref() == Some("owner") {
            LoopbackTrust::Owner
        } else {
            LoopbackTrust::Service
        };
        let warning = (trust == LoopbackTrust::Owner && input.hosted_workspace).then(|| {
            "OMB_LOOPBACK_TRUST=owner on a shared workspace: every bot's shell can change settings and approve cards as the owner".to_owned()
        });
        return (trust, "OMB_LOOPBACK_TRUST", warning);
    }
    if let Some(raw_text) = raw
        && requested.as_deref() != Some("")
    {
        let cleaned: String = raw_text
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            .take(40)
            .collect();
        return (
            LoopbackTrust::Service,
            "OMB_LOOPBACK_TRUST",
            Some(format!(
                "OMB_LOOPBACK_TRUST=\"{cleaned}\" is not owner or service; using service"
            )),
        );
    }
    if input.hosted_workspace {
        return (LoopbackTrust::Service, "hosted workspace", None);
    }
    (LoopbackTrust::Owner, "self-hosted default", None)
}

fn local_browser_trust(
    env: &HashMap<String, String>,
    from_source: bool,
    trust: LoopbackTrust,
) -> (bool, Option<String>) {
    if env.get(LOCAL_BROWSER_TRUST).map(String::as_str) != Some("1") {
        return (false, None);
    }
    if !from_source || trust != LoopbackTrust::Owner {
        return (
            false,
            Some(format!(
                "{LOCAL_BROWSER_TRUST} is ignored: it applies only to a development server run from source with owner trust"
            )),
        );
    }
    (
        true,
        Some(format!(
            "{LOCAL_BROWSER_TRUST}=1: browsers on this machine act as the owner (development only)"
        )),
    )
}

/// `resolveLoopbackTrust(input)`.
pub fn resolve_loopback_trust(input: &LoopbackTrustInput) -> LoopbackTrustResolution {
    let (trust, reason, resolved_warning) = loopback_trust(input);
    let (local_browsers, browser_warning) = local_browser_trust(
        &input.env,
        input.from_source && !input.desktop_managed,
        trust,
    );
    let warnings: Vec<&str> = [resolved_warning.as_deref(), browser_warning.as_deref()]
        .into_iter()
        .flatten()
        .filter(|w| !w.is_empty())
        .collect();
    let warning = (!warnings.is_empty()).then(|| warnings.join("; "));
    LoopbackTrustResolution {
        trust,
        reason: reason.to_owned(),
        warning,
        local_browsers,
    }
}

/// `net.isIP(hostname) === 4`: four decimal octets `0..=255`, no leading zeros except `"0"`.
fn is_ipv4(host: &str) -> bool {
    let mut parts = 0;
    for part in host.split('.') {
        parts += 1;
        let plain = !part.is_empty()
            && part.len() <= 3
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && (part.len() == 1 || !part.starts_with('0'));
        if !plain || !part.parse::<u16>().is_ok_and(|octet| octet <= 255) {
            return false;
        }
    }
    parts == 4
}

fn is_ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// `isLoopbackHost(host)`.
pub fn is_loopback_host(host: Option<&str>) -> bool {
    let Some(host) = host.filter(|host| !host.is_empty()) else {
        return false;
    };
    let value = js::trim(host).to_lowercase();
    if value.is_empty() {
        return false;
    }

    let mut hostname = value.as_str();
    if value.starts_with('[') {
        let Some(close) = value.find(']') else {
            return false;
        };
        let rest = &value[close + 1..];
        if !rest.is_empty() && !rest.strip_prefix(':').is_some_and(is_ascii_digits) {
            return false;
        }
        hostname = &value[1..close];
    } else if let (Some(first), Some(last)) = (value.find(':'), value.rfind(':'))
        && first == last
    {
        if !is_ascii_digits(&value[first + 1..]) {
            return false;
        }
        hostname = &value[..first];
    }

    if hostname == "localhost" || hostname == "localhost." {
        return true;
    }
    if is_ipv4(hostname) {
        return hostname.starts_with("127.");
    }
    hostname == "::1" || hostname == "0:0:0:0:0:0:0:1"
}

/// `fromBrowser(req)`.
pub fn from_browser(req: &Request) -> bool {
    if req.headers.contains_key("sec-fetch-site") || req.headers.contains_key("sec-fetch-dest") {
        return true;
    }
    req.headers
        .first("upgrade")
        .is_some_and(|upgrade| upgrade.to_lowercase() == "websocket")
        && req.headers.contains_key("origin")
}

/// `isAllowedOrigin(origin)`.
pub fn is_allowed_origin(origin: Option<&str>) -> bool {
    let Some(origin) = origin.filter(|origin| !origin.is_empty()) else {
        return true;
    };
    match Url::parse(origin) {
        Ok(parsed) => {
            is_loopback_host(parsed.host_str()) && matches!(parsed.scheme(), "http" | "https")
        }
        Err(_) => false,
    }
}

/// `requestOrigin(req)`.
pub fn request_origin(req: &Request) -> Option<String> {
    let host = req
        .headers
        .first("host")
        .map(js::trim)
        .filter(|host| !host.is_empty())?;
    let forwarded = req
        .headers
        .first("x-forwarded-proto")
        .and_then(|value| value.split(',').next())
        .map(|value| js::trim(value).to_lowercase());
    let proto = match forwarded.as_deref() {
        Some("https") => "https",
        Some("http") => "http",
        _ => "http",
    };
    Some(format!("{proto}://{}", host.to_lowercase()))
}

fn is_loopback_peer(address: &str) -> bool {
    address.starts_with("127.") || address == "::1" || address.starts_with("::ffff:127.")
}

/// `networkPeer(req)`: a TCP peer other than this machine.
pub fn network_peer(req: &Request) -> bool {
    req.socket
        .as_ref()
        .and_then(|socket| socket.remote_address.as_deref())
        .is_some_and(|address| !is_loopback_peer(address))
}

/// `ipcPeer(req)`: an IPC listener's only peer is a forwarding gateway, so its requests are remote.
pub fn ipc_peer(req: &Request) -> bool {
    req.socket
        .as_ref()
        .is_some_and(|socket| socket.remote_address.is_none() && socket.remote_family.is_none())
}

/// `isProxied(req)`.
pub fn is_proxied(req: &Request) -> bool {
    if ipc_peer(req) || network_peer(req) {
        return true;
    }
    PROXY_HEADERS
        .iter()
        .any(|name| req.headers.contains_key(name))
}

static LEGACY_ORIGINS: LazyLock<RwLock<HashSet<String>>> =
    LazyLock::new(|| RwLock::new(HashSet::new()));

/// `acceptLegacyOrigins(origins)`.
pub fn accept_legacy_origins<I, S>(origins: I)
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let set: HashSet<String> = origins.into_iter().map(Into::into).collect();
    if let Ok(mut guard) = LEGACY_ORIGINS.write() {
        *guard = set;
    }
}

fn is_legacy_origin(origin: &str) -> bool {
    LEGACY_ORIGINS
        .read()
        .map(|guard| guard.contains(origin))
        .unwrap_or(false)
}

/// `isSameOrigin(req)`.
pub fn is_same_origin(req: &Request) -> bool {
    let Some(origin) = req
        .headers
        .first("origin")
        .filter(|origin| !origin.is_empty())
    else {
        return true;
    };
    let Some(own) = request_origin(req) else {
        return false;
    };
    let presented = js::trim(origin).to_lowercase();
    presented == own || is_legacy_origin(&presented)
}

/// `fromOwnPage(req)`.
pub fn from_own_page(req: &Request) -> bool {
    if !from_browser(req) {
        return true;
    }
    let site = req
        .headers
        .first("sec-fetch-site")
        .map(|site| js::trim(site).to_lowercase());
    is_same_origin(req) && matches!(site.as_deref(), None | Some("same-origin") | Some("none"))
}

/// `provesSameOrigin(req)`: unlike [`is_same_origin`], a request with neither `Origin` nor
/// `Sec-Fetch-Site` fails.
pub fn proves_same_origin(req: &Request) -> bool {
    if req
        .headers
        .first("origin")
        .is_some_and(|origin| !origin.is_empty())
    {
        return is_same_origin(req);
    }
    req.headers
        .first("sec-fetch-site")
        .is_some_and(|site| js::trim(site).to_lowercase() == "same-origin")
}

/// `sanitizeSource(value)`: bounded and address-shaped.
pub fn sanitize_source(value: &str) -> String {
    let clean: String = value
        .chars()
        .filter(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '%' | '[' | ']' | '-')
        })
        .collect();
    let chosen = if clean.is_empty() {
        "unknown"
    } else {
        clean.as_str()
    };
    chosen.chars().take(64).collect()
}

/// `requestSource(req)`.
pub fn request_source(req: &Request) -> String {
    let peer = req
        .socket
        .as_ref()
        .and_then(|socket| socket.remote_address.as_deref())
        .filter(|address| !address.is_empty())
        .unwrap_or("unknown");
    let via_local_proxy = ipc_peer(req) || matches!(peer, "127.0.0.1" | "::1" | "::ffff:127.0.0.1");
    let forwarded = if via_local_proxy {
        req.headers
            .first("x-forwarded-for")
            .unwrap_or("")
            .split(',')
            .map(js::trim)
            .rfind(|hop| !hop.is_empty())
    } else {
        None
    };
    sanitize_source(forwarded.filter(|hop| !hop.is_empty()).unwrap_or(peer))
}

/// `labelFromUserAgent(userAgent)`.
pub fn label_from_user_agent(user_agent: Option<&str>) -> String {
    let ua = user_agent.unwrap_or("");
    if ua.is_empty() {
        return "Unnamed device".to_owned();
    }
    let browser = if ua.contains("Edg/") {
        "Edge"
    } else if ua.contains("OPR/") {
        "Opera"
    } else if ua.contains("Chrome/") {
        "Chrome"
    } else if ua.contains("Firefox/") {
        "Firefox"
    } else if ua.contains("Safari/") {
        "Safari"
    } else if ua.contains("curl/") {
        "curl"
    } else {
        "Client"
    };
    let os = if ua.contains("iPhone") {
        "iPhone"
    } else if ua.contains("iPad") {
        "iPad"
    } else if ua.contains("Android") {
        "Android"
    } else if ua.contains("Mac OS X") {
        "Mac"
    } else if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("Linux") {
        "Linux"
    } else {
        ""
    };
    if os.is_empty() {
        browser.to_owned()
    } else {
        format!("{browser} on {os}")
    }
}

/// `parseCookies(header)`. Returns an `IndexMap` preserving JavaScript `Map` insertion order.
pub fn parse_cookies(header: Option<&str>) -> IndexMap<String, String> {
    let mut out = IndexMap::new();
    let Some(header) = header.filter(|header| !header.is_empty()) else {
        return out;
    };
    for part in header.split(';') {
        let Some((raw_name, raw_value)) = part.split_once('=') else {
            continue;
        };
        let name = js::trim(raw_name);
        if name.is_empty() {
            continue;
        }
        out.insert(name.to_owned(), js::trim(raw_value).to_owned());
    }
    out
}

/// `bearerToken(header)`: matches `/^Bearer\s+(\S+)$/i` against `value.trim()`.
pub fn bearer_token(header: Option<&HeaderValue>) -> Option<String> {
    let value = header.and_then(HeaderValue::first)?;
    if value.is_empty() {
        return None;
    }
    let trimmed = js::trim(value);
    if trimmed.len() < 6 || !trimmed.as_bytes()[..6].eq_ignore_ascii_case(b"bearer") {
        return None;
    }
    let rest = &trimmed[6..];
    let first_non_space = rest.find(|c: char| !js::is_space(c))?;
    if first_non_space == 0 {
        return None;
    }
    let token = &rest[first_non_space..];
    if token.is_empty() || token.chars().any(js::is_space) {
        return None;
    }
    Some(token.to_owned())
}

/// `sessionCookieName(port, environmentId)`.
pub fn session_cookie_name(port: u16, environment_id: &str) -> String {
    let id: String = environment_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect();
    format!("omb_session_{port}_{id}")
}

/// Options for [`serialize_session_cookie`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SessionCookieOptions {
    pub secure: bool,
    pub max_age_seconds: f64,
}

/// `serializeSessionCookie(name, token, options)`.
pub fn serialize_session_cookie(name: &str, token: &str, options: SessionCookieOptions) -> String {
    let mut parts = vec![
        format!("{name}={token}"),
        "Path=/".to_owned(),
        "HttpOnly".to_owned(),
        "SameSite=Lax".to_owned(),
        format!("Max-Age={}", js::number_text(options.max_age_seconds)),
    ];
    if options.secure {
        parts.push("Secure".to_owned());
    }
    parts.join("; ")
}

/// `clearSessionCookie(name)`.
pub fn clear_session_cookie(name: &str) -> String {
    format!("{name}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
}

type RestrictedCheck<'a> = &'a dyn Fn(&SessionRecord, &str, &str, &Url) -> Option<String>;
type ScopeRefusalCheck<'a> = &'a dyn Fn(&str, &str) -> Option<String>;

/// `ResolveOptions` for [`resolve_request_auth`].
pub struct ResolveOptions<'a> {
    pub sessions: &'a mut SessionRegistry,
    pub cookie_name: &'a str,
    pub stream_path: &'a str,
    pub url: &'a Url,
    pub loopback_mutation_token: Option<&'a str>,
    pub companion_mutation_token: Option<&'a str>,
    pub features: Features,
    pub loopback_trust: Option<LoopbackTrust>,
    pub cli_owner_token: Option<&'a str>,
    pub trust_local_browser: bool,
    pub restricted: Option<RestrictedCheck<'a>>,
    pub scope_refusal: Option<ScopeRefusalCheck<'a>>,
}

struct MutatingPatterns {
    connector_status: Regex,
    webhook_address: Regex,
    local_computer: Regex,
    browser_ws: Regex,
    usb_phone_stream: Regex,
    cli_owner_route: Regex,
    companion_device: Regex,
}

static PATTERNS: LazyLock<MutatingPatterns> = LazyLock::new(|| {
    let compile = |pattern: &str| {
        Regex::new(&format!("(?-u){pattern}")).expect("static request-auth regex must compile")
    };
    MutatingPatterns {
        connector_status: compile(r"^/api/bots/[\w-]+/connector-cards/[\w-]+/status$"),
        webhook_address: compile(r"^/api/webhooks/[\w-]+/address$"),
        local_computer: compile(r"^/api/(?:bots/[\w-]+/)?local-computer$"),
        browser_ws: compile(r"^/api/bots/[\w-]+/browser/(?:stream|desktop)$"),
        usb_phone_stream: Regex::new(r"^/api/usb-phones/[^/]+/stream$")
            .expect("static request-auth regex must compile"),
        cli_owner_route: compile(r"^/api/auth/pairing$"),
        companion_device: compile(r"^[\w-]{1,128}$"),
    }
});

fn mutating_public_route(method: &str, path: &str) -> bool {
    let upper = method.to_uppercase();
    if upper == "GET" && PATTERNS.connector_status.is_match(path) {
        return true;
    }
    if path.starts_with("/api/desktop-viewer/") {
        return true;
    }
    if upper == "GET"
        && (PATTERNS.webhook_address.is_match(path) || PATTERNS.local_computer.is_match(path))
    {
        return true;
    }
    if upper == "GET" && path == "/api/setup-import/grok" {
        return true;
    }
    if PATTERNS.browser_ws.is_match(path) {
        return true;
    }
    if PATTERNS.usb_phone_stream.is_match(path) {
        return true;
    }
    if matches!(upper.as_str(), "GET" | "HEAD" | "OPTIONS") {
        return false;
    }
    !path.starts_with("/api/internal/")
        && path != "/api/testing/internal-capability"
        && path != "/api/auth/pair"
        && path != "/api/pair"
}

fn secure_token_match(actual: Option<&str>, expected: &str) -> bool {
    let Some(actual) = actual.filter(|actual| !actual.is_empty()) else {
        return false;
    };
    if expected.is_empty() {
        return false;
    }
    let left = actual.as_bytes();
    let right = expected.as_bytes();
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |diff, (l, r)| diff | (l ^ r))
            == 0
}

fn ticket_param(url: &Url) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == "ticket")
        .map(|(_, value)| value.into_owned())
}

/// `resolveRequestAuth(req, options)`.
pub fn resolve_request_auth(
    req: &Request,
    options: &mut ResolveOptions<'_>,
) -> Result<RequestAuthResult, SessionError> {
    let method = req.method.as_deref().unwrap_or("GET");
    let path = options.url.path();

    // A presented session credential wins over the loopback rule.
    let bearer = bearer_token(req.headers.get("authorization"));
    let cookie = parse_cookies(req.headers.first("cookie"))
        .get(options.cookie_name)
        .cloned();
    let ticket = if path == options.stream_path {
        ticket_param(options.url)
    } else {
        None
    };

    let mut session: Option<SessionRecord> = None;
    let mut via: Option<AuthVia> = None;
    if let Some(token) = bearer.as_deref().filter(|t| t.starts_with("omb_sess_")) {
        session = options.sessions.authenticate(Some(token))?;
        via = Some(AuthVia::Bearer);
    } else if let Some(ticket) = ticket.as_deref().filter(|t| !t.is_empty()) {
        session = options.sessions.redeem_stream_ticket(ticket)?;
        via = Some(AuthVia::Ticket);
    } else if let Some(cookie) = cookie.as_deref().filter(|c| !c.is_empty()) {
        session = options.sessions.authenticate(Some(cookie))?;
        via = Some(AuthVia::Cookie);
    }

    if let (Some(mut record), Some(via)) = (session, via) {
        if via == AuthVia::Cookie && !is_same_origin(req) {
            return Ok(RequestAuthResult::deny(
                403,
                "forbidden: cross-origin request",
            ));
        }
        // A browser sign-in's session is its cookie, never a bearer token.
        if via == AuthVia::Bearer && record.cookie_only {
            return Ok(RequestAuthResult::deny(
                401,
                "unauthorized: this session belongs to a browser; sign in with a pairing code",
            ));
        }
        if via == AuthVia::Cookie
            && record.cookie_only
            && (!matches!(method, "GET" | "HEAD" | "OPTIONS")
                || mutating_public_route(method, path))
            && !proves_same_origin(req)
        {
            return Ok(RequestAuthResult::deny(
                403,
                "forbidden: this browser's session makes changes only from its own page",
            ));
        }
        if let Some(narrowed) = options
            .restricted
            .and_then(|check| check(&record, method, path, options.url))
            .filter(|reason| !reason.is_empty())
        {
            return Ok(RequestAuthResult::deny(403, narrowed));
        }
        let needed = required_scope(method, path, options.features);
        if !record.scopes.contains(&needed) {
            let message = options
                .scope_refusal
                .and_then(|check| check(method, path))
                .unwrap_or_else(|| {
                    format!(
                        "forbidden: this session lacks the {} scope",
                        needed.as_str()
                    )
                });
            return Ok(RequestAuthResult::deny(403, message));
        }
        // Redeeming a stream ticket does not renew: an unattended open stream must not keep a
        // session alive.
        if via != AuthVia::Ticket
            && options.sessions.renew(&record.id)?
            && let Some(updated) = options.sessions.snapshot(&record.id)
        {
            record = updated;
        }
        let scopes = record.scopes.clone();
        return Ok(RequestAuthResult::allow(RequestAuth::Session {
            session: Box::new(record),
            via,
            scopes,
        }));
    }

    // A removed member's invalid credential must not fall back to loopback owner.
    if let Some(via) = via {
        let presented = match via {
            AuthVia::Bearer => bearer.as_deref(),
            AuthVia::Cookie => cookie.as_deref(),
            AuthVia::Ticket => None,
        };
        if let Some(presented) = presented.filter(|p| !p.is_empty())
            && options.sessions.left_team(presented)
        {
            return Ok(RequestAuthResult::deny(401, TEAM_LEFT_REFUSAL));
        }
        return Ok(RequestAuthResult::deny(
            401,
            "unauthorized: this session has expired or was revoked; pair this device again",
        ));
    }

    let proxied = is_proxied(req);
    let loopback = !proxied
        && is_loopback_host(req.headers.first("host"))
        && is_allowed_origin(req.headers.first("origin"));
    if loopback {
        let companion_token = req
            .headers
            .first("x-openmausbot-companion-auth")
            .filter(|token| !token.is_empty());
        if let (Some(companion_token), Some(_)) = (companion_token, options.loopback_mutation_token)
        {
            let device = req
                .headers
                .first("x-openmausbot-companion-device")
                .unwrap_or("");
            if !secure_token_match(
                Some(companion_token),
                options.companion_mutation_token.unwrap_or(""),
            ) || req.headers.exact_str("x-openmausbot-companion") != Some("1")
                || !PATTERNS.companion_device.is_match(device)
                || (companion_denial(method, path, true).is_some()
                    && !is_companion_notice(method, path))
            {
                return Ok(RequestAuthResult::deny(
                    403,
                    "forbidden: invalid companion request",
                ));
            }
            return Ok(RequestAuthResult::allow(RequestAuth::Loopback {
                scopes: LOOPBACK_SCOPES.to_vec(),
                trust: None,
                companion_device: Some(device.to_owned()),
            }));
        }
        let desktop_owner = options.loopback_mutation_token.is_some_and(|expected| {
            secure_token_match(req.headers.first(DESKTOP_OWNER_HEADER), expected)
        }) && from_own_page(req);
        if from_browser(req) && !desktop_owner && !options.trust_local_browser {
            return Ok(RequestAuthResult::deny(401, BROWSER_SIGN_IN));
        }
        if options.loopback_mutation_token.is_some()
            && mutating_public_route(method, path)
            && !desktop_owner
        {
            return Ok(RequestAuthResult::deny(
                403,
                "forbidden: this change must come from the desktop app or a paired device",
            ));
        }
        if options.loopback_mutation_token.is_none()
            && options.loopback_trust == Some(LoopbackTrust::Service)
        {
            if let Some(cli_token) = options.cli_owner_token.filter(|token| !token.is_empty())
                && PATTERNS.cli_owner_route.is_match(path)
                && matches!(method.to_uppercase().as_str(), "GET" | "POST")
                && secure_token_match(req.headers.first(CLI_OWNER_HEADER), cli_token)
            {
                return Ok(RequestAuthResult::allow(RequestAuth::Loopback {
                    scopes: LOOPBACK_SCOPES.to_vec(),
                    trust: None,
                    companion_device: None,
                }));
            }
            // On a shared server "local" includes every bot's shell: default deny outside SERVICE_ALLOW.
            if !service_allowed(method, path) {
                return Ok(RequestAuthResult::deny(
                    403,
                    "forbidden: on this shared server a local request without a session may only use the service routes; sign in to change settings, people or access",
                ));
            }
            return Ok(RequestAuthResult::allow(RequestAuth::Loopback {
                scopes: SERVICE_SCOPES.to_vec(),
                trust: Some(LoopbackTrust::Service),
                companion_device: None,
            }));
        }
        return Ok(RequestAuthResult::allow(RequestAuth::Loopback {
            scopes: LOOPBACK_SCOPES.to_vec(),
            trust: None,
            companion_device: None,
        }));
    }

    if proxied {
        return Ok(RequestAuthResult::deny(
            403,
            "forbidden: this request came through a proxy (pair this device to use the server remotely)",
        ));
    }
    if !is_loopback_host(req.headers.first("host")) {
        return Ok(RequestAuthResult::deny(
            403,
            "forbidden: loopback host required (pair this device to use the server remotely)",
        ));
    }
    Ok(RequestAuthResult::deny(
        403,
        "forbidden: cross-origin request",
    ))
}
