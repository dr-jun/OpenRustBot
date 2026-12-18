//! Terminal sign-in (`openmausbot login`, `server/routes/cli-login.ts`):
//!
//! A terminal posts a SHA-256 `verifierHash` (unauthenticated pre-gate), shows an 8-symbol
//! matching code (`XXXX-XXXX`), and polls with the secret `verifier` while an owner/admin approves
//! or denies the request behind the auth gate (`GET /api/auth/cli-login`,
//! `POST /api/auth/cli-login/{id}/allow|deny`).
//!
//! Security invariants preserved verbatim from `server/routes/cli-login.ts`:
//! - Never accepts requests from browsers (`fromBrowser(req)` -> 403).
//! - Refuses hosted workspaces (`refusal()`) and service-trust loopback (`loopbackRefusal()`).
//! - Strict JSON schemas (`startBody` <= 4 KiB, `pollBody` <= 1 KiB); bad/oversized bodies fall
//!   through `.catch(() => null)` identically (400 on start, 404 gone on poll).
//! - Waiting caps: at most 5 global and 2 per `requestSource(req)`; every waiting request expires
//!   after 10 minutes; every allowed session uncollected for > 2 minutes is automatically revoked.
//! - Poll verifies `sha256(verifier)` against `verifierHash` in constant time, collapses missing /
//!   invalid / mismatched / expired polls into one uniform `404 { state: "gone", error }` response,
//!   and deletes terminal (`allowed` / `denied` / `failed`) entries on first collection (single-use).
//! - Raw verifiers and minted session tokens are never logged.

use base64::Engine;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::js;
use crate::record::{PublicSession, Scope};
use crate::sessions::{
    Entropy, Exchange, ExchangeResult, OpenPairing, PAIRING_CODE_ALPHABET, SessionError,
    SessionRegistry, system_entropy,
};

/// How long a waiting CLI sign-in request stays open (`10 * 60_000` ms).
pub const CLI_LOGIN_TTL_MS: f64 = 10.0 * 60_000.0;
/// How long an allowed session waits for its terminal to collect it before being revoked unused.
pub const CLI_LOGIN_UNCOLLECTED_MS: f64 = 2.0 * 60_000.0;
/// Maximum waiting CLI sign-in requests across all sources.
pub const CLI_LOGIN_MAX_WAITING: usize = 5;
/// Maximum waiting CLI sign-in requests per `requestSource(req)`.
pub const CLI_LOGIN_MAX_WAITING_PER_SOURCE: usize = 2;
/// Body limit for `POST /api/auth/cli-login` (`readBody(req, 4_096)`).
pub const CLI_LOGIN_START_BODY_LIMIT: usize = 4_096;
/// Body limit for `POST /api/auth/cli-login/{id}` (`readBody(req, 1_024)`).
pub const CLI_LOGIN_POLL_BODY_LIMIT: usize = 1_024;
/// Recommended terminal poll interval in milliseconds.
pub const CLI_LOGIN_POLL_INTERVAL_MS: u64 = 1_000;

/// Lenient base64url decoder matching Node's `Buffer.from(s, "base64url")`, which ignores
/// non-canonical trailing bits on a 43-character string.
const NODE_BASE64URL: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Computes the base64url SHA-256 `verifierHash` sent to `POST /api/auth/cli-login`.
pub fn cli_login_verifier_hash(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// `^[\w-]{16,64}$` (`server/routes/cli-login.ts:20-21`).
pub fn is_cli_login_id(id: &str) -> bool {
    (16..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// `cleanLabel(value)` (`server/routes/cli-login.ts:54-55`):
/// removes Unicode `Cc` control characters and BiDi overrides/isolates (`U+061C`, `U+200E`,
/// `U+200F`, `U+202A..=U+202E`, `U+2066..=U+2069`), trims JS whitespace, slices to 80 UTF-16 code
/// units, and defaults empty strings to `"openmausbot CLI"`.
pub fn clean_cli_login_label(value: Option<&str>) -> String {
    let raw = value.unwrap_or("");
    let filtered: String = raw
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{061C}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                )
        })
        .collect();
    let trimmed = js::trim(&filtered);
    let sliced = js::slice_units(trimmed, 80);
    if sliced.is_empty() {
        "openmausbot CLI".to_owned()
    } else {
        sliced
    }
}

fn decode_verifier_hash(raw: &str) -> Option<[u8; 32]> {
    if raw.len() != 43
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let decoded = NODE_BASE64URL.decode(raw.as_bytes()).ok()?;
    decoded.try_into().ok()
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn matching_code(entropy: &mut Entropy) -> Result<String, SessionError> {
    let alphabet = PAIRING_CODE_ALPHABET.as_bytes();
    debug_assert_eq!(alphabet.len(), 32);
    let mut raw = [0_u8; 8];
    entropy(&mut raw).map_err(SessionError::Io)?;
    let mut out = String::with_capacity(9);
    for (idx, byte) in raw.into_iter().enumerate() {
        if idx == 4 {
            out.push('-');
        }
        out.push(alphabet[(byte as usize) & 31] as char);
    }
    Ok(out)
}

fn random_request_id(entropy: &mut Entropy) -> Result<String, SessionError> {
    let mut raw = [0_u8; 18];
    entropy(&mut raw).map_err(SessionError::Io)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw))
}

struct ParsedStart {
    label: Option<String>,
    scope: Option<Scope>,
    verifier_hash: [u8; 32],
}

/// Strict equivalent of `startBody` (`server/routes/cli-login.ts:46-50`).
fn parse_start_body(body: Option<&Value>) -> Option<ParsedStart> {
    let obj = body?.as_object()?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "label" | "scope" | "verifierHash") {
            return None;
        }
    }
    let hash_str = obj.get("verifierHash")?.as_str()?;
    let verifier_hash = decode_verifier_hash(hash_str)?;
    let label = match obj.get("label") {
        None => None,
        Some(value) => {
            let text = value.as_str()?;
            if js::utf16_len(text) > 200 {
                return None;
            }
            Some(text.to_owned())
        }
    };
    let scope = match obj.get("scope") {
        None => None,
        Some(value) => match value.as_str()? {
            "admin" => Some(Scope::Admin),
            "client" => Some(Scope::Client),
            _ => return None,
        },
    };
    Some(ParsedStart {
        label,
        scope,
        verifier_hash,
    })
}

/// Strict equivalent of `pollBody` (`server/routes/cli-login.ts:51`): returns `sha256(verifier)`.
fn parse_poll_verifier_digest(body: Option<&Value>) -> Option<[u8; 32]> {
    let obj = body?.as_object()?;
    if obj.len() != 1 || !obj.contains_key("verifier") {
        return None;
    }
    let verifier = obj.get("verifier")?.as_str()?;
    let units = js::utf16_len(verifier);
    if !(32..=128).contains(&units) {
        return None;
    }
    let digest = Sha256::digest(verifier.as_bytes());
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    Some(out)
}

#[derive(Clone, Debug)]
enum CliLoginState {
    Waiting,
    Allowed {
        token: String,
        session: PublicSession,
        answered_at: f64,
    },
    Denied,
    Failed {
        error: String,
    },
}

#[derive(Clone, Debug)]
struct CliLoginRequest {
    id: String,
    code: String,
    label: String,
    scopes: Vec<Scope>,
    local: bool,
    source: String,
    created_at: f64,
    expires_at: f64,
    verifier_hash: [u8; 32],
    state: CliLoginState,
}

impl CliLoginRequest {
    fn to_wire(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".to_owned(), Value::from(self.id.clone()));
        out.insert("code".to_owned(), Value::from(self.code.clone()));
        out.insert("label".to_owned(), Value::from(self.label.clone()));
        out.insert(
            "scopes".to_owned(),
            Value::Array(
                self.scopes
                    .iter()
                    .map(|s| Value::from(s.as_str()))
                    .collect(),
            ),
        );
        out.insert("local".to_owned(), Value::Bool(self.local));
        out.insert("source".to_owned(), Value::from(self.source.clone()));
        out.insert("createdAt".to_owned(), js::number(self.created_at));
        out.insert("expiresAt".to_owned(), js::number(self.expires_at));
        Value::Object(out)
    }
}

/// Inputs for `POST /api/auth/cli-login`.
pub struct CliLoginStartInput<'a> {
    pub is_json_content_type: bool,
    pub from_browser: bool,
    pub refusal: Option<&'a str>,
    pub local: bool,
    pub loopback_refusal: Option<&'a str>,
    pub source: String,
    pub body: Option<&'a Value>,
    pub now_ms: f64,
}

/// Result of a `CliLogin` state transition that may also require broadcasting `{ kind: "cli-login" }`
/// to admin SSE streams (0, 1, or 2 times: once from `waiting()` pruning an expired request and
/// once after recording the new/answered request, matching `server/routes/cli-login.ts:85,118,180,184`).
#[derive(Clone, Debug, PartialEq)]
pub struct CliLoginResponse {
    pub status: u16,
    pub body: Value,
    pub change_count: u8,
}

/// In-memory store for pending and recently answered CLI sign-in requests (`createCliLogin`).
pub struct CliLogin {
    requests: IndexMap<String, CliLoginRequest>,
    entropy: Entropy,
}

impl Default for CliLogin {
    fn default() -> Self {
        Self::new()
    }
}

impl CliLogin {
    pub fn new() -> Self {
        Self {
            requests: IndexMap::new(),
            entropy: system_entropy(),
        }
    }

    /// Creates a `CliLogin` with deterministic entropy for unit tests.
    pub fn with_entropy(entropy: Entropy) -> Self {
        Self {
            requests: IndexMap::new(),
            entropy,
        }
    }

    /// `prune()` (`server/routes/cli-login.ts:72-83`): revokes any allowed session left uncollected
    /// past `UNCOLLECTED_MS` (2 min), drops expired non-allowed requests past `expiresAt` (10 min),
    /// and reports whether the waiting set changed.
    pub fn prune(&mut self, now_ms: f64, sessions: &mut SessionRegistry) -> bool {
        let mut changed = false;
        let mut remove_ids = Vec::new();
        for (id, request) in &self.requests {
            match &request.state {
                CliLoginState::Allowed {
                    session,
                    answered_at,
                    ..
                } => {
                    if now_ms - *answered_at > CLI_LOGIN_UNCOLLECTED_MS {
                        let _ = sessions.revoke(&session.id);
                        remove_ids.push(id.clone());
                    }
                }
                CliLoginState::Waiting => {
                    if now_ms >= request.expires_at {
                        remove_ids.push(id.clone());
                        changed = true;
                    }
                }
                CliLoginState::Denied | CliLoginState::Failed { .. } => {
                    if now_ms >= request.expires_at {
                        remove_ids.push(id.clone());
                    }
                }
            }
        }
        for id in remove_ids {
            self.requests.shift_remove(&id);
        }
        changed
    }

    /// `waiting()` (`server/routes/cli-login.ts:84-87`): prunes and returns waiting requests sorted
    /// by `createdAt` ascending along with whether pruning removed a waiting entry.
    pub fn waiting(&mut self, now_ms: f64, sessions: &mut SessionRegistry) -> (Vec<Value>, bool) {
        let changed = self.prune(now_ms, sessions);
        let mut open: Vec<&CliLoginRequest> = self
            .requests
            .values()
            .filter(|request| matches!(request.state, CliLoginState::Waiting))
            .collect();
        open.sort_by(|a, b| a.created_at.total_cmp(&b.created_at));
        (
            open.into_iter().map(CliLoginRequest::to_wire).collect(),
            changed,
        )
    }

    /// `POST /api/auth/cli-login` (`server/routes/cli-login.ts:89-120`).
    pub fn start(
        &mut self,
        input: CliLoginStartInput<'_>,
        sessions: &mut SessionRegistry,
    ) -> CliLoginResponse {
        if !input.is_json_content_type {
            return CliLoginResponse {
                status: 415,
                body: json!({
                    "error": "send the sign-in request as JSON (content-type: application/json)"
                }),
                change_count: 0,
            };
        }
        if input.from_browser {
            return CliLoginResponse {
                status: 403,
                body: json!({
                    "error": "a terminal sign-in starts from the openmausbot command, not a web page"
                }),
                change_count: 0,
            };
        }
        if let Some(refusal) = input.refusal {
            return CliLoginResponse {
                status: 403,
                body: json!({ "error": refusal }),
                change_count: 0,
            };
        }
        if input.local
            && let Some(local_refusal) = input.loopback_refusal
        {
            return CliLoginResponse {
                status: 403,
                body: json!({ "error": local_refusal }),
                change_count: 0,
            };
        }
        let Some(parsed) = parse_start_body(input.body) else {
            return CliLoginResponse {
                status: 400,
                body: json!({
                    "error": "send verifierHash (the SHA-256 of a secret only the terminal keeps, base64url), and optionally label and scope (admin or client)"
                }),
                change_count: 0,
            };
        };
        let pruned_changed = self.prune(input.now_ms, sessions);
        let prune_events = u8::from(pruned_changed);
        let mut waiting_total = 0_usize;
        let mut waiting_source = 0_usize;
        for req in self.requests.values() {
            if matches!(req.state, CliLoginState::Waiting) {
                waiting_total += 1;
                if req.source == input.source {
                    waiting_source += 1;
                }
            }
        }
        if waiting_total >= CLI_LOGIN_MAX_WAITING
            || waiting_source >= CLI_LOGIN_MAX_WAITING_PER_SOURCE
        {
            return CliLoginResponse {
                status: 429,
                body: json!({
                    "error": "too many terminal sign-ins are waiting: allow or deny them in MausBot, or wait ten minutes"
                }),
                change_count: prune_events,
            };
        }

        let id = match random_request_id(&mut self.entropy) {
            Ok(id) => id,
            Err(error) => {
                return CliLoginResponse {
                    status: 500,
                    body: json!({ "error": error.to_string() }),
                    change_count: prune_events,
                };
            }
        };
        let code = match matching_code(&mut self.entropy) {
            Ok(code) => code,
            Err(error) => {
                return CliLoginResponse {
                    status: 500,
                    body: json!({ "error": error.to_string() }),
                    change_count: prune_events,
                };
            }
        };
        let scopes = match parsed.scope {
            Some(Scope::Client) => vec![Scope::Client],
            Some(Scope::Admin) | None => vec![Scope::Admin, Scope::Client],
        };
        let expires_at = input.now_ms + CLI_LOGIN_TTL_MS;
        let request = CliLoginRequest {
            id: id.clone(),
            code: code.clone(),
            label: clean_cli_login_label(parsed.label.as_deref()),
            scopes,
            local: input.local,
            source: input.source,
            created_at: input.now_ms,
            expires_at,
            verifier_hash: parsed.verifier_hash,
            state: CliLoginState::Waiting,
        };
        self.requests.insert(id.clone(), request);

        let mut out = Map::new();
        out.insert("id".to_owned(), Value::from(id));
        out.insert("code".to_owned(), Value::from(code));
        out.insert("expiresAt".to_owned(), js::number(expires_at));
        out.insert(
            "intervalMs".to_owned(),
            Value::from(CLI_LOGIN_POLL_INTERVAL_MS),
        );
        // `waiting()` emits once if `prune()` removed an expired waiting entry, then `start()`
        // emits again after inserting the new request (`server/routes/cli-login.ts:85, 118`).
        CliLoginResponse {
            status: 201,
            body: Value::Object(out),
            change_count: prune_events + 1,
        }
    }

    /// `POST /api/auth/cli-login/{id}` (`server/routes/cli-login.ts:122-137`).
    pub fn poll(
        &mut self,
        id: &str,
        is_json_content_type: bool,
        body: Option<&Value>,
        now_ms: f64,
        sessions: &mut SessionRegistry,
        environment: impl FnOnce() -> Value,
    ) -> (u16, Value) {
        if !is_json_content_type {
            return (
                415,
                json!({ "error": "send the poll as JSON (content-type: application/json)" }),
            );
        }
        let presented = parse_poll_verifier_digest(body);
        self.prune(now_ms, sessions);

        let matched = self
            .requests
            .get(id)
            .zip(presented.as_ref())
            .is_some_and(|(req, digest)| constant_time_eq_32(digest, &req.verifier_hash));
        if !matched {
            let mut out = Map::new();
            out.insert("state".to_owned(), Value::from("gone"));
            out.insert(
                "error".to_owned(),
                Value::from("no such sign-in request: it ended, or was never made here"),
            );
            return (404, Value::Object(out));
        }
        if let Some(req) = self.requests.get(id)
            && matches!(req.state, CliLoginState::Waiting)
        {
            let mut out = Map::new();
            out.insert("state".to_owned(), Value::from("waiting"));
            out.insert("expiresAt".to_owned(), js::number(req.expires_at));
            return (202, Value::Object(out));
        }

        // Single-use collection: remove terminal request immediately.
        let Some(req) = self.requests.shift_remove(id) else {
            return (
                404,
                json!({
                    "state": "gone",
                    "error": "no such sign-in request: it ended, or was never made here"
                }),
            );
        };
        match req.state {
            CliLoginState::Allowed { token, session, .. } => {
                let mut out = Map::new();
                out.insert("state".to_owned(), Value::from("allowed"));
                out.insert("token".to_owned(), Value::from(token));
                out.insert("session".to_owned(), session.to_value());
                out.insert("environment".to_owned(), environment());
                (200, Value::Object(out))
            }
            CliLoginState::Denied => {
                let mut out = Map::new();
                out.insert("state".to_owned(), Value::from("denied"));
                out.insert(
                    "error".to_owned(),
                    Value::from("the sign-in was denied in MausBot"),
                );
                (403, Value::Object(out))
            }
            CliLoginState::Failed { error } => {
                let mut out = Map::new();
                out.insert("state".to_owned(), Value::from("failed"));
                out.insert(
                    "error".to_owned(),
                    Value::from(if error.is_empty() {
                        "the sign-in could not be completed".to_owned()
                    } else {
                        error
                    }),
                );
                (403, Value::Object(out))
            }
            CliLoginState::Waiting => unreachable!("waiting branch returned above"),
        }
    }

    /// `POST /api/auth/cli-login/{id}/allow|deny` (`server/routes/cli-login.ts:152-186`).
    pub fn answer(
        &mut self,
        id: &str,
        allow: bool,
        now_ms: f64,
        sessions: &mut SessionRegistry,
    ) -> CliLoginResponse {
        let prune_events = u8::from(self.prune(now_ms, sessions));
        let Some(request) = self
            .requests
            .get_mut(id)
            .filter(|req| matches!(req.state, CliLoginState::Waiting))
        else {
            return CliLoginResponse {
                status: 404,
                body: json!({ "error": "that sign-in request ended" }),
                change_count: prune_events,
            };
        };

        if !allow {
            request.state = CliLoginState::Denied;
            let mut out = Map::new();
            out.insert("ok".to_owned(), Value::Bool(true));
            out.insert("state".to_owned(), Value::from("denied"));
            return CliLoginResponse {
                status: 200,
                body: Value::Object(out),
                change_count: prune_events + 1,
            };
        }

        let opened = match sessions.open_pairing(OpenPairing {
            scopes: Some(request.scopes.clone()),
            label: Some(request.label.clone()),
            ..Default::default()
        }) {
            Ok(opened) => opened,
            Err(error) => {
                let msg = error.to_string();
                request.state = CliLoginState::Failed { error: msg.clone() };
                return CliLoginResponse {
                    status: 403,
                    body: json!({ "error": msg }),
                    change_count: prune_events + 1,
                };
            }
        };

        match sessions.exchange(&Exchange {
            code: opened.credential,
            label: request.label.clone(),
            source: request.source.clone(),
            fallback_label: None,
            attempt_id: None,
            browser: false,
        }) {
            Ok(ExchangeResult::Opened { token, session }) => {
                request.state = CliLoginState::Allowed {
                    token,
                    session,
                    answered_at: now_ms,
                };
                let mut out = Map::new();
                out.insert("ok".to_owned(), Value::Bool(true));
                out.insert("state".to_owned(), Value::from("allowed"));
                CliLoginResponse {
                    status: 200,
                    body: Value::Object(out),
                    change_count: prune_events + 1,
                }
            }
            Ok(ExchangeResult::Refused { error, .. }) => {
                let msg = error.error;
                request.state = CliLoginState::Failed { error: msg.clone() };
                CliLoginResponse {
                    status: 403,
                    body: json!({ "error": msg }),
                    change_count: prune_events + 1,
                }
            }
            // In the original (`server/routes/cli-login.ts:161`), `sessions.exchange` is outside
            // `try/catch`, so a persistence/I/O error bubbles to the top-level 500 handler
            // (`server/index.ts:15055-15060`), leaving the request in `Waiting` state and skipping
            // the post-answer `deps.changed()` call (`server/routes/cli-login.ts:184`).
            Err(error) => CliLoginResponse {
                status: 500,
                body: json!({ "error": error.to_string() }),
                change_count: prune_events,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::json;

    use super::*;
    use crate::sessions::Options;

    fn hash_verifier(verifier: &str) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
    }

    fn read_clock(clock: &Mutex<f64>) -> f64 {
        *clock.lock().unwrap()
    }

    fn advance_clock(clock: &Mutex<f64>, delta: f64) {
        *clock.lock().unwrap() += delta;
    }

    fn temp_sessions(clock: Arc<Mutex<f64>>) -> (SessionRegistry, std::path::PathBuf) {
        let mut rand = [0_u8; 8];
        getrandom::fill(&mut rand).unwrap();
        let hex: String = rand.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("orb-cli-login-{hex}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mut opts = Options::new(dir.join("sessions.json").to_string_lossy().into_owned());
        opts.now = Box::new(move || read_clock(&clock));
        let reg = SessionRegistry::open(opts).unwrap();
        (reg, dir)
    }

    #[test]
    fn clean_label_strips_control_and_bidi_chars_and_defaults() {
        assert_eq!(clean_cli_login_label(None), "openmausbot CLI");
        assert_eq!(
            clean_cli_login_label(Some("  \u{202E}\u{0007}\t ")),
            "openmausbot CLI"
        );
        assert_eq!(
            clean_cli_login_label(Some("  \u{2066}My\u{001b} Term\u{200F}\u{061C}  ")),
            "My Term"
        );
        let long = "a".repeat(120);
        assert_eq!(clean_cli_login_label(Some(&long)).len(), 80);
    }

    #[test]
    fn start_refusals_follow_exact_decision_order() {
        let clock = Arc::new(Mutex::new(1_790_000_000_000.0));
        let (mut sessions, dir) = temp_sessions(clock.clone());
        let mut cli = CliLogin::new();
        let verifier = "synthetic-verifier-0123456789abcdef0123456789";
        let vh = hash_verifier(verifier);

        // 1. Non-JSON -> 415 beats browser/refusal/body checks
        let r = cli.start(
            CliLoginStartInput {
                is_json_content_type: false,
                from_browser: true,
                refusal: Some("portal"),
                local: true,
                loopback_refusal: Some("shared"),
                source: "127.0.0.1".into(),
                body: None,
                now_ms: read_clock(&clock),
            },
            &mut sessions,
        );
        assert_eq!(r.status, 415);

        // 2. Browser -> 403 beats hosted refusal
        let r = cli.start(
            CliLoginStartInput {
                is_json_content_type: true,
                from_browser: true,
                refusal: Some("portal"),
                local: true,
                loopback_refusal: Some("shared"),
                source: "127.0.0.1".into(),
                body: None,
                now_ms: read_clock(&clock),
            },
            &mut sessions,
        );
        assert_eq!(r.status, 403);
        assert!(r.body["error"].as_str().unwrap().contains("not a web page"));

        // 3. Hosted workspace refusal -> 403 beats loopback refusal
        let r = cli.start(
            CliLoginStartInput {
                is_json_content_type: true,
                from_browser: false,
                refusal: Some("Sign in through the workspace portal."),
                local: true,
                loopback_refusal: Some("shared"),
                source: "127.0.0.1".into(),
                body: None,
                now_ms: read_clock(&clock),
            },
            &mut sessions,
        );
        assert_eq!(r.status, 403);
        assert_eq!(r.body["error"], "Sign in through the workspace portal.");

        // 4. Service-trust local refusal -> 403 only when local==true
        let r = cli.start(
            CliLoginStartInput {
                is_json_content_type: true,
                from_browser: false,
                refusal: None,
                local: true,
                loopback_refusal: Some("on this shared server a program here may not ask to sign in: run openmausbot login on your own computer"),
                source: "127.0.0.1".into(),
                body: Some(&json!({ "verifierHash": vh })),
                now_ms: read_clock(&clock),
            },
            &mut sessions,
        );
        assert_eq!(r.status, 403);
        assert!(r.body["error"].as_str().unwrap().contains("shared server"));

        // 5. Strict body validation rejects unknown keys, bad scope, bad hash, too-long label
        for bad in [
            json!({}),
            json!({ "verifierHash": vh, "extra": 1 }),
            json!({ "verifierHash": vh, "scope": "owner" }),
            json!({ "verifierHash": "too-short" }),
            json!({ "verifierHash": vh, "label": "x".repeat(201) }),
            json!({ "verifierHash": vh, "label": null }),
        ] {
            let r = cli.start(
                CliLoginStartInput {
                    is_json_content_type: true,
                    from_browser: false,
                    refusal: None,
                    local: true,
                    loopback_refusal: None,
                    source: "127.0.0.1".into(),
                    body: Some(&bad),
                    now_ms: read_clock(&clock),
                },
                &mut sessions,
            );
            assert_eq!(r.status, 400, "bad body {bad}");
        }

        let _ = sessions.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn caps_ttl_uncollected_revoke_allow_deny_and_single_use_poll() {
        let clock = Arc::new(Mutex::new(1_790_000_000_000.0));
        let (mut sessions, dir) = temp_sessions(clock.clone());
        let mut cli = CliLogin::new();

        let v1 = "synthetic-verifier-one-00000000000000000000";
        let v2 = "synthetic-verifier-two-00000000000000000000";
        let v3 = "synthetic-verifier-three-000000000000000000";

        // Per-source cap = 2
        let s1 = cli.start(
            CliLoginStartInput {
                is_json_content_type: true,
                from_browser: false,
                refusal: None,
                local: true,
                loopback_refusal: None,
                source: "198.51.100.1".into(),
                body: Some(&json!({ "verifierHash": hash_verifier(v1), "label": "Term 1", "scope": "client" })),
                now_ms: read_clock(&clock),
            },
            &mut sessions,
        );
        assert_eq!(s1.status, 201);
        let id1 = s1.body["id"].as_str().unwrap().to_owned();
        assert!(is_cli_login_id(&id1));
        assert_eq!(s1.body["code"].as_str().unwrap().len(), 9);
        assert_eq!(s1.body["intervalMs"], 1000);

        let s2 = cli.start(
            CliLoginStartInput {
                is_json_content_type: true,
                from_browser: false,
                refusal: None,
                local: false,
                loopback_refusal: None,
                source: "198.51.100.1".into(),
                body: Some(&json!({ "verifierHash": hash_verifier(v2), "label": "Term 2" })),
                now_ms: read_clock(&clock) + 10.0,
            },
            &mut sessions,
        );
        assert_eq!(s2.status, 201);
        let id2 = s2.body["id"].as_str().unwrap().to_owned();

        // 3rd from same source -> 429
        let s3_same = cli.start(
            CliLoginStartInput {
                is_json_content_type: true,
                from_browser: false,
                refusal: None,
                local: false,
                loopback_refusal: None,
                source: "198.51.100.1".into(),
                body: Some(&json!({ "verifierHash": hash_verifier(v3) })),
                now_ms: read_clock(&clock) + 20.0,
            },
            &mut sessions,
        );
        assert_eq!(s3_same.status, 429);

        // Global cap = 5 across sources
        for idx in 0..3 {
            let src = format!("198.51.100.{}", 10 + idx);
            let r = cli.start(
                CliLoginStartInput {
                    is_json_content_type: true,
                    from_browser: false,
                    refusal: None,
                    local: false,
                    loopback_refusal: None,
                    source: src,
                    body: Some(&json!({ "verifierHash": hash_verifier(v3) })),
                    now_ms: read_clock(&clock) + 30.0 + idx as f64,
                },
                &mut sessions,
            );
            assert_eq!(r.status, 201);
        }
        let s6_global = cli.start(
            CliLoginStartInput {
                is_json_content_type: true,
                from_browser: false,
                refusal: None,
                local: false,
                loopback_refusal: None,
                source: "198.51.100.99".into(),
                body: Some(&json!({ "verifierHash": hash_verifier(v3) })),
                now_ms: read_clock(&clock) + 40.0,
            },
            &mut sessions,
        );
        assert_eq!(s6_global.status, 429);

        // Poll waiting -> 202; wrong verifier -> uniform 404 gone; short verifier -> 404 gone
        let (st, body) = cli.poll(
            &id1,
            true,
            Some(&json!({ "verifier": v1 })),
            read_clock(&clock) + 50.0,
            &mut sessions,
            || json!({ "environmentId": "env-1" }),
        );
        assert_eq!(st, 202);
        assert_eq!(body["state"], "waiting");

        let (st_bad, body_bad) = cli.poll(
            &id1,
            true,
            Some(&json!({ "verifier": v2 })),
            read_clock(&clock) + 50.0,
            &mut sessions,
            || json!({}),
        );
        assert_eq!(st_bad, 404);
        assert_eq!(body_bad["state"], "gone");

        // Deny id1 -> answer 200, poll 403 denied, second poll 404 gone (single-use!)
        let denied = cli.answer(&id1, false, read_clock(&clock) + 60.0, &mut sessions);
        assert_eq!(denied.status, 200);
        assert_eq!(denied.body, json!({ "ok": true, "state": "denied" }));
        assert_eq!(denied.change_count, 1);

        let (st_den, body_den) = cli.poll(
            &id1,
            true,
            Some(&json!({ "verifier": v1 })),
            read_clock(&clock) + 70.0,
            &mut sessions,
            || json!({}),
        );
        assert_eq!(st_den, 403);
        assert_eq!(body_den["state"], "denied");

        let (st_den2, body_den2) = cli.poll(
            &id1,
            true,
            Some(&json!({ "verifier": v1 })),
            read_clock(&clock) + 80.0,
            &mut sessions,
            || json!({}),
        );
        assert_eq!(st_den2, 404);
        assert_eq!(body_den2["state"], "gone");

        // Allow id2 -> answer 200, poll 200 with token/session/environment, second poll 404 gone!
        let allowed = cli.answer(&id2, true, read_clock(&clock) + 90.0, &mut sessions);
        assert_eq!(allowed.status, 200);
        assert_eq!(allowed.body, json!({ "ok": true, "state": "allowed" }));
        let (st_ok, body_ok) = cli.poll(
            &id2,
            true,
            Some(&json!({ "verifier": v2 })),
            read_clock(&clock) + 100.0,
            &mut sessions,
            || json!({ "environmentId": "env-1" }),
        );
        assert_eq!(st_ok, 200);
        assert_eq!(body_ok["state"], "allowed");
        assert!(body_ok["token"].as_str().unwrap().starts_with("omb_sess_"));
        assert_eq!(body_ok["session"]["label"], "Term 2");
        assert_eq!(body_ok["environment"]["environmentId"], "env-1");
        let minted_id = body_ok["session"]["id"].as_str().unwrap().to_owned();
        assert!(sessions.is_live(&minted_id).unwrap());

        let (st_ok2, _) = cli.poll(
            &id2,
            true,
            Some(&json!({ "verifier": v2 })),
            read_clock(&clock) + 110.0,
            &mut sessions,
            || json!({}),
        );
        assert_eq!(st_ok2, 404);

        // Uncollected allowed session past UNCOLLECTED_MS (2 min) is automatically revoked!
        let (open_list, _) = cli.waiting(read_clock(&clock) + 120.0, &mut sessions);
        let id_uncollected = open_list[0]["id"].as_str().unwrap().to_owned();
        let allow_uncollected = cli.answer(
            &id_uncollected,
            true,
            read_clock(&clock) + 130.0,
            &mut sessions,
        );
        assert_eq!(allow_uncollected.status, 200);
        let sessions_before = sessions.list(None).unwrap().len();
        assert_eq!(sessions_before, 2);

        // Advance clock past UNCOLLECTED_MS (120_000 ms)
        advance_clock(&clock, CLI_LOGIN_UNCOLLECTED_MS + 200.0);
        let (_, _) = cli.waiting(read_clock(&clock), &mut sessions);
        // The uncollected session MUST be revoked!
        assert_eq!(sessions.list(None).unwrap().len(), 1);
        assert!(sessions.is_live(&minted_id).unwrap());

        // Advance clock past CLI_LOGIN_TTL_MS (10 min) -> remaining waiting requests expire & broadcast changed=true
        advance_clock(&clock, CLI_LOGIN_TTL_MS);
        let (remaining, changed) = cli.waiting(read_clock(&clock), &mut sessions);
        assert!(remaining.is_empty());
        assert!(changed);

        let _ = sessions.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expiry_during_start_and_answer_emits_two_cli_login_changes() {
        let clock = Arc::new(Mutex::new(2_000_000_000_000.0));
        let (mut sessions, dir) = temp_sessions(Arc::clone(&clock));
        let mut cli = CliLogin::new();

        // Start req1 at t0 -> no prior expiry -> change_count == 1.
        let r1 = cli.start(
            CliLoginStartInput {
                is_json_content_type: true,
                from_browser: false,
                refusal: None,
                local: true,
                loopback_refusal: None,
                source: "127.0.0.1".to_owned(),
                body: Some(
                    &json!({ "verifierHash": hash_verifier("verifier-expiry-01-secret-value-aa") }),
                ),
                now_ms: read_clock(&clock),
            },
            &mut sessions,
        );
        assert_eq!(r1.status, 201);
        assert_eq!(r1.change_count, 1);

        // Advance past req1 TTL -> starting req2 prunes req1 (1st event) and adds req2 (2nd event).
        advance_clock(&clock, CLI_LOGIN_TTL_MS + 10.0);
        let r2 = cli.start(
            CliLoginStartInput {
                is_json_content_type: true,
                from_browser: false,
                refusal: None,
                local: true,
                loopback_refusal: None,
                source: "127.0.0.1".to_owned(),
                body: Some(
                    &json!({ "verifierHash": hash_verifier("verifier-expiry-02-secret-value-bb") }),
                ),
                now_ms: read_clock(&clock),
            },
            &mut sessions,
        );
        assert_eq!(r2.status, 201);
        assert_eq!(r2.change_count, 2);

        // Start req3 halfway through req2's TTL -> change_count == 1 (nothing expired yet).
        advance_clock(&clock, CLI_LOGIN_TTL_MS / 2.0);
        let r3 = cli.start(
            CliLoginStartInput {
                is_json_content_type: true,
                from_browser: false,
                refusal: None,
                local: true,
                loopback_refusal: None,
                source: "127.0.0.1".to_owned(),
                body: Some(
                    &json!({ "verifierHash": hash_verifier("verifier-expiry-03-secret-value-cc") }),
                ),
                now_ms: read_clock(&clock),
            },
            &mut sessions,
        );
        assert_eq!(r3.status, 201);
        assert_eq!(r3.change_count, 1);
        let id3 = r3.body["id"].as_str().unwrap().to_owned();

        // Advance so req2 expires while req3 is still waiting -> answering req3 emits 2 events
        // (1st from pruning req2 inside `waiting()`, 2nd after answering req3).
        advance_clock(&clock, CLI_LOGIN_TTL_MS / 2.0 + 10.0);
        let ans = cli.answer(&id3, false, read_clock(&clock), &mut sessions);
        assert_eq!(ans.status, 200);
        assert_eq!(ans.change_count, 2);

        let _ = sessions.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn exchange_io_error_returns_500_and_leaves_request_waiting() {
        use std::os::unix::fs::PermissionsExt;

        let clock = Arc::new(Mutex::new(2_100_000_000_000.0));
        let (mut sessions, dir) = temp_sessions(Arc::clone(&clock));
        let mut cli = CliLogin::new();

        let verifier = "verifier-io-error-01-secret-value-aa";
        let started = cli.start(
            CliLoginStartInput {
                is_json_content_type: true,
                from_browser: false,
                refusal: None,
                local: true,
                loopback_refusal: None,
                source: "127.0.0.1".to_owned(),
                body: Some(&json!({ "verifierHash": hash_verifier(verifier), "label": "IO Test" })),
                now_ms: read_clock(&clock),
            },
            &mut sessions,
        );
        assert_eq!(started.status, 201);
        let id = started.body["id"].as_str().unwrap().to_owned();

        // Make sessions directory read-only so `open_pairing` (in-memory) succeeds while
        // `exchange` fails persisting `sessions.json` with an I/O error.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let failed = cli.answer(&id, true, read_clock(&clock) + 10.0, &mut sessions);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(failed.status, 500, "unexpected body: {}", failed.body);
        assert_eq!(failed.change_count, 0);
        assert!(failed.body["error"].as_str().is_some_and(|s| !s.is_empty()));

        // Request MUST remain in `Waiting` state and still be listed + pollable as 202 waiting.
        let (waiting, _) = cli.waiting(read_clock(&clock) + 20.0, &mut sessions);
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0]["id"], id);
        let (poll_st, poll_body) = cli.poll(
            &id,
            true,
            Some(&json!({ "verifier": verifier })),
            read_clock(&clock) + 30.0,
            &mut sessions,
            || json!({}),
        );
        assert_eq!(poll_st, 202);
        assert_eq!(poll_body["state"], "waiting");

        // Once disk is writable again, retrying `allow` succeeds with 200.
        let retried = cli.answer(&id, true, read_clock(&clock) + 40.0, &mut sessions);
        assert_eq!(retried.status, 200);
        assert_eq!(retried.change_count, 1);

        let _ = sessions.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
