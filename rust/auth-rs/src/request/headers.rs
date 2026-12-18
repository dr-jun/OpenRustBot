//! Plain HTTP request representation, Node `IncomingMessage` header folding, and request URL
//! construction matching `server/index.ts`.
//!
//! No HTTP server crate (`axum`, `hyper`, etc.) is linked here: callers convert their server's
//! request into [`Request`] (or fold raw `(name, value)` header pairs through
//! [`fold_node_headers`]).

use indexmap::IndexMap;
use serde_json::{Map, Value};
use url::{ParseError, Url};

/// A header value as Node's `IncomingMessage.headers` exposes it: either a single string or an
/// array of strings (`set-cookie`, or a caller-constructed array).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeaderValue {
    One(String),
    Many(Vec<String>),
}

impl HeaderValue {
    /// `headerValue(value)` of `server/request-auth.ts`: `Array.isArray(value) ? value[0] : value`.
    pub fn first(&self) -> Option<&str> {
        match self {
            Self::One(value) => Some(value.as_str()),
            Self::Many(values) => values.first().map(String::as_str),
        }
    }

    /// Exact string equality against `req.headers[name]` (returns `None` for array values).
    pub fn as_exact_str(&self) -> Option<&str> {
        match self {
            Self::One(value) => Some(value.as_str()),
            Self::Many(_) => None,
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::One(value) => Value::from(value.clone()),
            Self::Many(values) => Value::Array(values.iter().cloned().map(Value::from).collect()),
        }
    }
}

/// `IncomingMessage.headers`: lowercase header names mapped to [`HeaderValue`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NodeHeaders {
    inner: IndexMap<String, HeaderValue>,
}

impl NodeHeaders {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: impl Into<String>, value: HeaderValue) {
        self.inner.insert(name.into(), value);
    }

    pub fn insert_one(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.inner
            .insert(name.into(), HeaderValue::One(value.into()));
    }

    pub fn get(&self, name: &str) -> Option<&HeaderValue> {
        self.inner.get(name)
    }

    /// Whether `req.headers[name] !== undefined`.
    pub fn contains_key(&self, name: &str) -> bool {
        self.inner.contains_key(name)
    }

    /// `headerValue(req.headers[name])`.
    pub fn first(&self, name: &str) -> Option<&str> {
        self.inner.get(name).and_then(HeaderValue::first)
    }

    /// Exact string value of `req.headers[name]` (not array).
    pub fn exact_str(&self, name: &str) -> Option<&str> {
        self.inner.get(name).and_then(HeaderValue::as_exact_str)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &HeaderValue)> {
        self.inner.iter().map(|(k, v)| (k.as_str(), v))
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        for (k, v) in &self.inner {
            out.insert(k.clone(), v.to_value());
        }
        Value::Object(out)
    }
}

/// The 18 single-value headers whose duplicates Node's `IncomingMessage._addHeaderLine` drops
/// (keeping the first value, default `joinDuplicateHeaders = false`). Verified directly against
/// Node 24 (`v24.22.3`).
const NODE_DROP_DUPLICATE_HEADERS: &[&str] = &[
    "age",
    "authorization",
    "content-length",
    "content-type",
    "etag",
    "expires",
    "from",
    "host",
    "if-modified-since",
    "if-unmodified-since",
    "last-modified",
    "location",
    "max-forwards",
    "proxy-authorization",
    "referer",
    "retry-after",
    "server",
    "user-agent",
];

/// Folds raw `(name, value)` HTTP header pairs into Node's `IncomingMessage.headers` shape:
///
/// - Header names are lowercased (`field.toLowerCase()`).
/// - `set-cookie`: always collected as `HeaderValue::Many(Vec<String>)` (even for one header).
/// - `cookie`: duplicates joined with `"; "`.
/// - The 18 known single-value headers (`host`, `authorization`, `user-agent`, ...): first value
///   wins, duplicates dropped.
/// - Every other header: duplicates joined with `", "`.
pub fn fold_node_headers<'a, I>(raw: I) -> NodeHeaders
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut headers = NodeHeaders::new();
    for (name, value) in raw {
        let key = name.to_lowercase();
        if key == "set-cookie" {
            match headers.inner.get_mut(&key) {
                Some(HeaderValue::Many(list)) => list.push(value.to_owned()),
                Some(HeaderValue::One(existing)) => {
                    let first = std::mem::take(existing);
                    headers
                        .inner
                        .insert(key, HeaderValue::Many(vec![first, value.to_owned()]));
                }
                None => {
                    headers
                        .inner
                        .insert(key, HeaderValue::Many(vec![value.to_owned()]));
                }
            }
        } else if key == "cookie" {
            match headers.inner.get_mut(&key) {
                Some(HeaderValue::One(existing)) => {
                    existing.push_str("; ");
                    existing.push_str(value);
                }
                Some(HeaderValue::Many(_)) | None => {
                    headers
                        .inner
                        .insert(key, HeaderValue::One(value.to_owned()));
                }
            }
        } else if NODE_DROP_DUPLICATE_HEADERS.contains(&key.as_str()) {
            headers
                .inner
                .entry(key)
                .or_insert_with(|| HeaderValue::One(value.to_owned()));
        } else {
            match headers.inner.get_mut(&key) {
                Some(HeaderValue::One(existing)) => {
                    existing.push_str(", ");
                    existing.push_str(value);
                }
                Some(HeaderValue::Many(_)) | None => {
                    headers
                        .inner
                        .insert(key, HeaderValue::One(value.to_owned()));
                }
            }
        }
    }
    headers
}

/// The `req.socket` fields read by `request-auth.ts` (`remoteAddress`, `remoteFamily`).
///
/// - `Request.socket == None`: no socket (matches bare `{ headers, method }` objects).
/// - `Some(PeerSocket { remote_address: None, remote_family: None })`: Unix / IPC socket (`ipcPeer`
///   returns `true`).
/// - `Some(PeerSocket { remote_address: Some(addr), .. })`: TCP peer (`networkPeer` checks `addr`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PeerSocket {
    pub remote_address: Option<String>,
    pub remote_family: Option<String>,
}

/// Plain HTTP request input to the functions ported from `server/request-auth.ts`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    /// `req.method`; `None` defaults to `"GET"` in `resolve_request_auth`.
    pub method: Option<String>,
    /// `req.headers` in Node's folded form.
    pub headers: NodeHeaders,
    /// `req.socket`, when present.
    pub socket: Option<PeerSocket>,
}

/// Normalizes relative targets that start with two or more `/` or `\` against a special non-file
/// base URL (`http:`, `https:`, `ws:`, `wss:`, `ftp:`) per WHATWG URL §4.3 "special authority
/// ignore slashes state". `url::Url::join` in `rust-url 2.5` rejects `///api/bots` with
/// `EmptyHost`, whereas Node's WHATWG URL parser skips all leading `/` and `\` and parses
/// `http://api/bots` (pathname `/bots`).
fn normalize_relative_special_authority<'a>(
    target: &'a str,
    base: &Url,
) -> std::borrow::Cow<'a, str> {
    if !matches!(base.scheme(), "http" | "https" | "ws" | "wss" | "ftp") {
        return std::borrow::Cow::Borrowed(target);
    }
    let trimmed = target.trim_matches(|c: char| c <= ' ');
    let stripped: String = trimmed
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'/' | b'\\') && matches!(bytes[1], b'/' | b'\\') {
        let rest = stripped.trim_start_matches(['/', '\\']);
        return std::borrow::Cow::Owned(format!("//{rest}"));
    }
    std::borrow::Cow::Borrowed(target)
}

/// Builds `options.url` exactly as `server/index.ts` does:
/// `new URL(req.url ?? "/", "http://localhost:" + PORT)`.
pub fn parse_request_url(target: Option<&str>, port: u16) -> Result<Url, ParseError> {
    let base = Url::parse(&format!("http://localhost:{port}"))?;
    let target = target.unwrap_or("/");
    let normalized = normalize_relative_special_authority(target, &base);
    base.join(&normalized)
}

/// Builds `options.url` against an arbitrary base URL (e.g. `"http://x"` in tests).
pub fn parse_request_url_with_base(target: Option<&str>, base: &str) -> Result<Url, ParseError> {
    let base = Url::parse(base)?;
    let target = target.unwrap_or("/");
    let normalized = normalize_relative_special_authority(target, &base);
    base.join(&normalized)
}
