//! The webhook receiver (`server/webhook-ingress.ts`, K170): a listener of its own beside the app's,
//! which takes only `GET /health` and `POST /hooks/{endpointId}[/{secret}]`.
//!
//! The listener itself is the front door's (`rust/app`); this module answers what it is asked, in
//! two steps as the original does: [`gate`] decides from the request line and headers alone (a bad
//! secret is refused before any of the body is read), and [`deliver`] takes the body.

use serde_json::{Value, json};

use super::{Refusal, WebhookEvent};
use crate::turn::App;

/// `MAX_WEBHOOK_BODY_BYTES`.
pub const MAX_WEBHOOK_BODY_BYTES: usize = 256 * 1024;

/// `webhookIngressStatus()` (`server/index.ts:9394-9398`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngressStatus {
    pub available: bool,
    pub base_url: String,
    pub error: Option<String>,
}

impl IngressStatus {
    pub fn to_json(&self) -> Value {
        let mut status = json!({ "available": self.available, "baseUrl": self.base_url });
        if let Some(error) = &self.error {
            status["error"] = Value::String(error.clone());
        }
        status
    }
}

/// `WEBHOOK_PORT`: `Number(process.env.OMB_WEBHOOK_PORT || PORT + 1)`. `Err` holds what `Number`
/// makes of a value that is no port (`NaN`, a fraction, out of range), as the original's status
/// shows it.
pub fn webhook_port(configured: Option<&str>, app_port: u16) -> Result<u16, String> {
    let Some(raw) = configured.filter(|raw| !raw.is_empty()) else {
        return Ok(app_port.wrapping_add(1));
    };
    let number = openmausbot_runtime::js::to_number(raw).unwrap_or(f64::NAN);
    if number.fract() == 0.0 && (0.0..65_536.0).contains(&number) {
        return Ok(number as u16);
    }
    Err(crate::js_text::number_string(number))
}

/// `advertisedWebhookBase(raw)`: an absolute http(s) URL without trailing slashes.
pub fn advertised_webhook_base(raw: &str) -> Result<String, String> {
    match url::Url::parse(raw) {
        Ok(url) if url.scheme() == "http" || url.scheme() == "https" => {
            Ok(raw.trim_end_matches('/').to_owned())
        }
        _ => Err(format!(
            "webhook public base URL must be an absolute http(s) URL such as https://bots.example.com, got \"{raw}\""
        )),
    }
}

/// What `server.listen(port)` throws for a port that is no port (`ERR_SOCKET_BAD_PORT`), given
/// what `Number` made of it.
pub fn bad_port(number: &str) -> String {
    format!("options.port should be >= 0 and < 65536. Received type number ({number}).")
}

/// A listen that failed, in Node's words (`listen EADDRINUSE: address already in use
/// 127.0.0.1:8800`): libuv's code and text for the error, then the address or socket path.
pub fn listen_error(error: &std::io::Error, place: &str) -> String {
    let known = match error.kind() {
        std::io::ErrorKind::AddrInUse => Some(("EADDRINUSE", "address already in use")),
        std::io::ErrorKind::PermissionDenied => Some(("EACCES", "permission denied")),
        std::io::ErrorKind::AddrNotAvailable => Some(("EADDRNOTAVAIL", "address not available")),
        std::io::ErrorKind::NotFound => Some(("ENOENT", "no such file or directory")),
        std::io::ErrorKind::NotADirectory => Some(("ENOTDIR", "not a directory")),
        std::io::ErrorKind::ReadOnlyFilesystem => Some(("EROFS", "read-only file system")),
        std::io::ErrorKind::InvalidFilename => Some(("ENAMETOOLONG", "name too long")),
        std::io::ErrorKind::InvalidInput => Some(("EINVAL", "invalid argument")),
        _ => None,
    };
    match known {
        Some((code, text)) => format!("listen {code}: {text} {place}"),
        None => format!("listen: {error} {place}"),
    }
}

/// What the receiver answers.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Json(u16, Value),
    NotPorted(String),
}

/// What [`gate`] decided.
#[derive(Debug, Clone, PartialEq)]
pub enum Gate {
    Reply(Reply),
    /// Let in: read the body (at most [`MAX_WEBHOOK_BODY_BYTES`]) and hand it to [`deliver`].
    Read {
        endpoint_id: String,
        secret: String,
    },
}

/// The request's headers as Node's `req.headers` holds them.
pub struct Headers(auth_rs::NodeHeaders);

impl Headers {
    /// `(name, value)` pairs as sent; values read as Latin-1, as Node reads them.
    pub fn new<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> Self {
        let decoded: Vec<(String, String)> = pairs
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.iter().map(|&b| b as char).collect()))
            .collect();
        Self(auth_rs::fold_node_headers(
            decoded
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        ))
    }

    /// `header(req, name)`.
    fn get(&self, name: &str) -> Option<&str> {
        self.0.first(name)
    }

    /// The first of `names` that is sent, trimmed, when not empty.
    fn first_of(&self, names: &[&str]) -> Option<String> {
        let value = names.iter().find_map(|name| self.get(name))?;
        let value = crate::js::trim(value);
        (!value.is_empty()).then(|| value.to_owned())
    }

    fn delivery_id(&self) -> Option<String> {
        self.first_of(&[
            "idempotency-key",
            "x-webhook-id",
            "x-github-delivery",
            "webhook-id",
        ])
    }

    fn event_name(&self) -> Option<String> {
        self.first_of(&[
            "x-github-event",
            "x-webhook-event",
            "x-event-type",
            "ce-type",
        ])
    }

    /// `bearerSecret(req)`.
    fn bearer_secret(&self) -> String {
        let authorization = self.get("authorization").unwrap_or("");
        let bearer = bearer_token(authorization)
            .map(|token| crate::js::trim(token).to_owned())
            .filter(|token| !token.is_empty());
        bearer
            .or_else(|| {
                self.get("x-openmaus-secret")
                    .map(|secret| crate::js::trim(secret).to_owned())
                    .filter(|secret| !secret.is_empty())
            })
            .unwrap_or_default()
    }

    /// What `recordUnauthorized` and `recordRejected` keep of the request.
    fn summary(&self) -> WebhookEvent {
        WebhookEvent {
            content_type: self.get("content-type").map(str::to_owned),
            event_name: self.event_name(),
            delivery_id: self.delivery_id(),
            ..WebhookEvent::default()
        }
    }
}

/// `/^Bearer\s+(.+)$/i`: `.` takes no line terminator.
fn bearer_token(value: &str) -> Option<&str> {
    let head = value.get(..6)?;
    if !head.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let rest = &value[6..];
    let token = rest.trim_start_matches(crate::js::is_ws);
    if token.len() == rest.len() || token.is_empty() {
        return None;
    }
    // A JavaScript `\s+` gives back characters to `.+`; `.+` takes no line terminator.
    if value.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    Some(token)
}

/// `decodeURIComponent`: none where it throws.
fn decode_uri_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = text.get(at + 1..at + 3)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `^/hooks/(wh_[A-Za-z0-9_-]+)(?:/([^/]+))?$`.
fn hook_path(path: &str) -> Option<(&str, Option<&str>)> {
    let rest = path.strip_prefix("/hooks/")?;
    let (endpoint, secret) = match rest.split_once('/') {
        Some((endpoint, secret)) => {
            if secret.is_empty() || secret.contains('/') {
                return None;
            }
            (endpoint, Some(secret))
        }
        None => (rest, None),
    };
    let id = endpoint.strip_prefix("wh_")?;
    (!id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
    .then_some((endpoint, secret))
}

/// `PUBLIC_PATH` of the Bot API's door on this receiver (`server/bot-api-host.ts:28`).
fn bot_api_path(path: &str) -> bool {
    path.strip_prefix("/hooks/api/bots/")
        .and_then(|rest| rest.strip_suffix("/messages"))
        .is_some_and(|id| {
            (1..=128).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
}

fn error(status: u16, message: &str) -> Reply {
    Reply::Json(status, json!({ "error": message }))
}

/// The receiver's first look (`createWebhookIngressHandler`, up to reading the body).
pub fn gate(app: &App, method: &str, target: &str, headers: &Headers) -> Gate {
    let Ok(url) = url::Url::parse("http://localhost").and_then(|base| base.join(target)) else {
        return Gate::Reply(error(400, "Invalid request URL"));
    };
    let path = url.path();
    if method == "GET" && path == "/health" {
        return Gate::Reply(Reply::Json(
            200,
            json!({ "app": "openmausbot-webhooks", "ready": true }),
        ));
    }
    if bot_api_path(path) {
        return Gate::Reply(Reply::NotPorted(
            "the Bot API's door on the webhook receiver".to_owned(),
        ));
    }
    let Some((endpoint_id, in_path)) = hook_path(path) else {
        return Gate::Reply(error(404, "Unknown webhook endpoint"));
    };
    if method != "POST" {
        return Gate::Reply(error(405, "Webhooks accept POST requests"));
    }
    // `claimRequest`: a server a move froze takes no delivery.
    if let Some(said) = app.move_freeze().refusal() {
        return Gate::Reply(error(409, &said));
    }
    // A secret in the path that does not decode leaves none: the bearer is not asked then.
    let secret = match in_path.map(decode_uri_component) {
        Some(Some(decoded)) if !decoded.is_empty() => decoded,
        Some(None) => String::new(),
        _ => headers.bearer_secret(),
    };
    let mut store = app.store();
    let mut webhooks = app.webhooks();
    if !webhooks.authorize(endpoint_id, &secret) {
        let mut host = app.webhook_host(&mut store);
        webhooks.record_unauthorized(endpoint_id, &headers.summary(), &mut host);
        return Gate::Reply(error(401, "Invalid webhook URL or secret"));
    }
    Gate::Read {
        endpoint_id: endpoint_id.to_owned(),
        secret,
    }
}

/// Why the body could not be had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyError {
    TooLarge,
    Unreadable,
}

/// How many levels of a JSON body are kept. The original keeps any depth `JSON.parse` reads, and
/// its previews give up somewhere past a few thousand levels, where its stack runs out.
const PAYLOAD_DEPTH: usize = 1_000;

/// Whether a `\u` escape in `text` stands for half a surrogate pair, which a JavaScript string
/// keeps and a Rust one cannot (ADR-037).
fn lone_surrogate_escape(text: &str) -> bool {
    let bytes = text.as_bytes();
    let unit = |at: usize| -> Option<u16> {
        (bytes.get(at) == Some(&b'\\') && bytes.get(at + 1) == Some(&b'u'))
            .then(|| text.get(at + 2..at + 6))
            .flatten()
            .and_then(|hex| u16::from_str_radix(hex, 16).ok())
    };
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            at += 1;
            continue;
        }
        match unit(at) {
            Some(0xD800..=0xDBFF) => {
                if !matches!(unit(at + 6), Some(0xDC00..=0xDFFF)) {
                    return true;
                }
                at += 12;
            }
            Some(0xDC00..=0xDFFF) => return true,
            Some(_) => at += 6,
            None => at += 2,
        }
    }
    false
}

/// `parsePayload(raw, contentType)`.
fn parse_payload(raw: &str, content_type: &str) -> Result<Value, Reply> {
    if raw.is_empty() {
        return Ok(json!({}));
    }
    if content_type.contains("application/json") || content_type.contains("+json") {
        let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        let Some((payload, cut)) = crate::js_text::json_parse_kept(text, PAYLOAD_DEPTH) else {
            return Err(error(400, "Invalid JSON webhook body"));
        };
        if cut {
            return Err(Reply::NotPorted(format!(
                "a JSON webhook body nested more than {PAYLOAD_DEPTH} levels deep"
            )));
        }
        if lone_surrogate_escape(text) {
            return Err(Reply::NotPorted(
                "a JSON webhook body holding half a surrogate pair (ADR-037)".to_owned(),
            ));
        }
        return Ok(payload);
    }
    if content_type.contains("application/x-www-form-urlencoded") {
        let mut fields = serde_json::Map::new();
        for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
            fields.insert(key.into_owned(), Value::String(value.into_owned()));
        }
        return Ok(Value::Object(super::schema::js_object(fields)));
    }
    Ok(Value::String(raw.to_owned()))
}

/// The rest of the receiver: the body, and what the delivery does.
pub fn deliver(
    app: &App,
    endpoint_id: &str,
    secret: &str,
    headers: &Headers,
    body: Result<&[u8], BodyError>,
) -> Reply {
    let rejected = |status: u16, message: &str| {
        let mut store = app.store();
        let mut webhooks = app.webhooks();
        let mut host = app.webhook_host(&mut store);
        match webhooks.record_rejected(endpoint_id, status, message, &headers.summary(), &mut host)
        {
            Ok(_) => error(status, message),
            Err(Refusal::Status(status, message)) => error(status, &message),
            Err(Refusal::NotPorted(reason)) => Reply::NotPorted(reason),
        }
    };
    let raw = match body {
        Ok(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Err(BodyError::TooLarge) => return rejected(413, "Webhook body is too large"),
        Err(BodyError::Unreadable) => return rejected(400, "Could not read webhook body"),
    };
    let content_type = headers
        .get("content-type")
        .and_then(|kind| kind.split(';').next())
        .map(|kind| crate::js::trim(kind).to_lowercase())
        .unwrap_or_else(|| "text/plain".to_owned());
    let payload = match parse_payload(&raw, &content_type) {
        Ok(payload) => payload,
        Err(Reply::NotPorted(reason)) => return Reply::NotPorted(reason),
        Err(_) => return rejected(400, "Invalid JSON webhook body"),
    };
    let event = WebhookEvent {
        payload: Some(payload),
        content_type: Some(content_type),
        event_name: headers.event_name(),
        user_agent: headers.get("user-agent").map(str::to_owned),
        delivery_id: headers.delivery_id(),
    };
    let mut store = app.store();
    let mut webhooks = app.webhooks();
    let mut host = app.webhook_host(&mut store);
    match webhooks.receive(endpoint_id, secret, &event, &mut host) {
        Ok(receipt) => {
            let mut answer = serde_json::Map::new();
            answer.insert("accepted".into(), Value::Bool(true));
            answer.extend(receipt);
            Reply::Json(202, Value::Object(answer))
        }
        Err(Refusal::Status(status, message)) => {
            if (status == 400 || status == 413)
                && let Err(Refusal::NotPorted(reason)) = webhooks.record_rejected(
                    endpoint_id,
                    status,
                    &message,
                    &headers.summary(),
                    &mut host,
                )
            {
                return Reply::NotPorted(reason);
            }
            error(status, &message)
        }
        Err(Refusal::NotPorted(reason)) => Reply::NotPorted(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_as_the_original_matches_them() {
        assert_eq!(hook_path("/hooks/wh_abc"), Some(("wh_abc", None)));
        assert_eq!(
            hook_path("/hooks/wh_abc/s%20x"),
            Some(("wh_abc", Some("s%20x")))
        );
        assert_eq!(hook_path("/hooks/wh_/x"), None);
        assert_eq!(hook_path("/hooks/wh_a/"), None);
        assert_eq!(hook_path("/hooks/wh_a/b/c"), None);
        assert!(bot_api_path("/hooks/api/bots/b1/messages"));
        assert!(!bot_api_path("/hooks/api/bots//messages"));
    }

    #[test]
    fn bearer_and_uri_decoding() {
        assert_eq!(bearer_token("Bearer  abc "), Some("abc "));
        assert_eq!(bearer_token("bearer\tx"), Some("x"));
        assert_eq!(bearer_token("Bearerx"), None);
        assert_eq!(bearer_token("Bearer "), None);
        assert_eq!(decode_uri_component("a%20b"), Some("a b".to_owned()));
        assert_eq!(decode_uri_component("%E0%A4%A"), None);
        assert_eq!(decode_uri_component("%ED%A0%80"), None);
    }

    #[test]
    fn ports_as_number_reads_them() {
        assert_eq!(webhook_port(None, 8080), Ok(8081));
        assert_eq!(webhook_port(Some(""), 8080), Ok(8081));
        assert_eq!(webhook_port(Some(" 9000 "), 8080), Ok(9000));
        assert_eq!(webhook_port(Some("0x10"), 8080), Ok(16));
        assert_eq!(webhook_port(Some("abc"), 8080), Err("NaN".to_owned()));
        assert_eq!(webhook_port(Some("70000"), 8080), Err("70000".to_owned()));
    }
}
