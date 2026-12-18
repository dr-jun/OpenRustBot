//! `SessionRegistry` of `server/sessions.ts`: pairing codes (60-bit, single use, 10 minutes unless
//! asked for up to a day), sessions (256-bit, only the sha256 stored) and stream tickets (an
//! EventSource cannot set headers).
//!
//! Statement for statement the original's: what is checked first, what a refusal consumes, what is
//! written and when. The clock, the randomness and the sign-in list are given by the caller.

use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use indexmap::IndexMap;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::js;
use crate::record::{
    Authority, PublicSession, SCOPES, Scope, SessionRecord, TeamMember, TeamRole, read_file,
    scopes_value, write_file,
};
use crate::text::{UserError, UserErrorKey, user_error};

pub const PAIRING_CODE_ALPHABET: &str = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
pub const PAIRING_CODE_LENGTH: usize = 12;
/// The high-entropy credential a QR carries instead of the code.
pub const PAIRING_CREDENTIAL_PREFIX: &str = "omb_pair_";
pub const PAIRING_CODE_TTL_MS: f64 = 600_000.0;
pub const PAIRING_CODE_MAX_TTL_MS: f64 = 86_400_000.0;
const DAY_MS: f64 = 86_400_000.0;
/// A team session the roster check keeps alive was used within this long.
const TEAM_ACTIVE_MS: f64 = 3_600_000.0;
/// `TEAM_SESSION_MAX_MS` (`server/cloud-team.ts`): a team session ends within the hour of its last check.
pub const TEAM_SESSION_MAX_MS: f64 = 3_600_000.0;
pub const STREAM_TICKET_TTL_MS: f64 = 300_000.0;
/// A consumed code re-presented with the same client-made attempt id gets the same answer.
pub const EXCHANGE_REPLAY_MS: f64 = 60_000.0;
pub const MAX_STREAM_TICKETS_PER_SESSION: usize = 5;
const LAST_SEEN_WRITE_INTERVAL_MS: f64 = 60_000.0;
/// Behind a proxy that names no client, every visitor arrives as loopback (or over IPC, "unknown").
/// Locking that address would let a stranger lock the owner out, so their wrong codes burn the open
/// codes instead and a new one is made.
const UNNAMED_SOURCES: &str = "unnamed sources";
const OPEN_MARKER_TEXT: &str = "Session registry is open.\n";

/// How many failures within how long lock a source for how long.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lockout {
    pub failures: u32,
    pub window_ms: f64,
    pub lock_ms: f64,
}

/// Slow-down only: a 60-bit code cannot be guessed online in a day, and sources are shared (NAT).
pub const PAIRING_LOCKOUT: Lockout = Lockout {
    failures: 5,
    window_ms: 300_000.0,
    lock_ms: 300_000.0,
};
/// Everything else a source can get wrong: an email sign-in, a Cloud home's request signature.
pub const LOCKOUT: Lockout = Lockout {
    failures: 10,
    window_ms: 60_000.0,
    lock_ms: 60_000.0,
};

/// `daysMs`: not clamped, an invalid value falls back to the default, so a typo never becomes a policy.
pub fn days_ms(value: Option<&str>, fallback_days: f64) -> f64 {
    let days = value.map_or(f64::NAN, js::to_number);
    let ok = days.is_finite() && days.fract() == 0.0 && (1.0..=3650.0).contains(&days);
    (if ok { days } else { fallback_days }) * DAY_MS
}

/// How long a session lives: `SESSION_TTL_MS` and `SESSION_MAX_AGE_MS`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Policy {
    /// A session used with half its term or less left renews for the full term.
    pub session_ttl_ms: f64,
    /// Renewal never passes this, so a stolen cookie has a bounded life.
    pub session_max_age_ms: f64,
}

impl Default for Policy {
    fn default() -> Self {
        Self::from_env(None, None)
    }
}

impl Policy {
    /// From `OMB_SESSION_TTL_DAYS` (default 30) and `OMB_SESSION_MAX_DAYS` (default 180).
    pub fn from_env(ttl_days: Option<&str>, max_days: Option<&str>) -> Self {
        Self {
            session_ttl_ms: days_ms(ttl_days, 30.0),
            session_max_age_ms: days_ms(max_days, 180.0),
        }
    }

    fn renew_when_left_ms(self) -> f64 {
        self.session_ttl_ms / 2.0
    }
}

/// `cookieMaxAgeSeconds`.
pub fn cookie_max_age_seconds(expires_at: f64, now: f64) -> f64 {
    ((expires_at - now) / 1000.0).floor().max(1.0)
}

/// `teamSessionExpiresAt`.
fn team_session_expires_at(created_at: f64, proposed: f64) -> f64 {
    proposed.min(created_at + TEAM_SESSION_MAX_MS)
}

/// sha256 of a text, in hex.
pub fn sha256_hex(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `Buffer.from(text, "hex")`: the bytes of the leading pairs of hex digits.
fn hex_bytes(text: &str) -> Vec<u8> {
    let digits: Vec<Option<u32>> = text.chars().map(|c| c.to_digit(16)).collect();
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map_while(|[high, low]| Some(((*high)? * 16 + (*low)?) as u8))
        .collect()
}

/// `sameDigest`: the two hex texts are the same bytes, compared without stopping at the first difference.
fn same_digest(a: &str, b: &str) -> bool {
    let (left, right) = (hex_bytes(a), hex_bytes(b));
    left.len() == right.len()
        && left
            .iter()
            .zip(&right)
            .fold(0, |difference, (l, r)| difference | (l ^ r))
            == 0
}

/// The English fallback's clock; a client words `until` in its own time zone.
fn utc_clock(at: f64) -> String {
    let minutes = (at.trunc() / 60_000.0).floor().rem_euclid(1440.0) as u32;
    format!("{:02}:{:02} UTC", minutes / 60, minutes % 60)
}

/// `deviceLabel`: a label without control characters or the marks that reorder the text around it.
fn device_label(value: Option<&str>) -> String {
    let kept: String = value
        .unwrap_or("")
        .chars()
        .filter(|c| {
            !(c.is_control()
                || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        })
        .collect();
    js::trim(&kept).to_owned()
}

fn unnamed_source(source: &str) -> bool {
    source == "unknown"
        || source == "::1"
        || source
            .strip_prefix("::ffff:")
            .unwrap_or(source)
            .starts_with("127.")
}

/// `/^[\w-]{min,max}$/`.
fn is_word(text: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// `isPairingCredential`.
pub fn is_pairing_credential(value: &str) -> bool {
    value.starts_with(PAIRING_CREDENTIAL_PREFIX)
}

/// Where the randomness comes from: fills the bytes it is given.
pub type Entropy = Box<dyn FnMut(&mut [u8]) -> Result<(), String> + Send>;

/// The operating system's randomness.
pub fn system_entropy() -> Entropy {
    Box::new(|bytes| getrandom::fill(bytes).map_err(|error| error.to_string()))
}

/// `generatePairingCode`: 12 symbols, rejection-sampled so every symbol is equally likely.
pub fn generate_pairing_code(entropy: &mut Entropy) -> Result<String, String> {
    let alphabet = PAIRING_CODE_ALPHABET.as_bytes();
    let limit = 256 / alphabet.len() * alphabet.len();
    let mut code = String::new();
    while code.len() < PAIRING_CODE_LENGTH {
        let mut bytes = [0_u8; PAIRING_CODE_LENGTH];
        entropy(&mut bytes)?;
        for byte in bytes {
            if usize::from(byte) >= limit {
                continue;
            }
            code.push(char::from(alphabet[usize::from(byte) % alphabet.len()]));
            if code.len() == PAIRING_CODE_LENGTH {
                break;
            }
        }
    }
    Ok(code)
}

fn random_base64url(entropy: &mut Entropy, bytes: usize) -> Result<String, String> {
    let mut buffer = vec![0_u8; bytes];
    entropy(&mut buffer)?;
    Ok(URL_SAFE_NO_PAD.encode(buffer))
}

/// `generatePairingCredential`: 9 + 43 characters, a length the Android companion checks exactly.
pub fn generate_pairing_credential(entropy: &mut Entropy) -> Result<String, String> {
    Ok(format!(
        "{PAIRING_CREDENTIAL_PREFIX}{}",
        random_base64url(entropy, 32)?
    ))
}

/// A version 4 UUID of 16 random bytes, as `randomUUID()` writes it.
fn uuid_text(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// `randomUUID()`.
fn random_uuid(entropy: &mut Entropy) -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    entropy(&mut bytes)?;
    Ok(uuid_text(bytes))
}

/// `PairingRequest`: the body of `POST /api/auth/pairing`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PairingRequest {
    pub label: Option<String>,
    pub scopes: Option<Vec<Scope>>,
    /// Keeps the code open up to a day.
    pub ttl_ms: Option<f64>,
    /// Makes the session the code opens an access token that lasts this long.
    pub token_ttl_ms: Option<f64>,
}

impl PairingRequest {
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        if let Some(label) = &self.label {
            out.insert("label".to_owned(), Value::from(label.clone()));
        }
        if let Some(scopes) = &self.scopes {
            out.insert("scopes".to_owned(), scopes_value(scopes));
        }
        if let Some(ttl_ms) = self.ttl_ms {
            out.insert("ttlMs".to_owned(), js::number(ttl_ms));
        }
        if let Some(token_ttl_ms) = self.token_ttl_ms {
            out.insert("tokenTtlMs".to_owned(), js::number(token_ttl_ms));
        }
        Value::Object(out)
    }
}

/// `within`: absent, or a whole number in the range; anything else is refused.
fn within(value: Option<&Value>, min: f64, max: f64) -> Result<Option<f64>, ()> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        Value::Number(number) => number
            .as_f64()
            .filter(|n| n.fract() == 0.0 && *n >= min && *n <= max)
            .map(Some)
            .ok_or(()),
        _ => Err(()),
    }
}

/// `pairingRequest`: the request a body asks for, or the sentence that refuses it.
pub fn pairing_request(body: &Value, policy: Policy) -> Result<PairingRequest, String> {
    let empty = Map::new();
    let record = body.as_object().unwrap_or(&empty);
    let ttl_ms = within(record.get("ttlMs"), 60_000.0, PAIRING_CODE_MAX_TTL_MS).map_err(|()| {
        "ttlMs must be a whole number of milliseconds, from one minute to 24 hours".to_owned()
    })?;
    let token_ttl_ms = within(
        record.get("tokenTtlMs"),
        60_000.0,
        policy.session_max_age_ms,
    )
    .map_err(|()| {
        format!(
            "a token lasts from one minute to {} days on this server (OMB_SESSION_MAX_DAYS)",
            js::number_text((policy.session_max_age_ms / DAY_MS).floor())
        )
    })?;
    Ok(PairingRequest {
        label: record
            .get("label")
            .and_then(Value::as_str)
            .map(str::to_owned),
        scopes: record
            .get("scopes")
            .and_then(Value::as_array)
            .map(|scopes| {
                scopes
                    .iter()
                    .filter_map(|scope| scope.as_str().and_then(Scope::parse))
                    .collect()
            }),
        ttl_ms,
        token_ttl_ms,
    })
}

/// The sign-in list could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unreadable;

/// `EmailScopesResolver`: what an address may do by the sign-in list, `None` when it is not on it.
pub type EmailScopes = Arc<dyn Fn(&str) -> Result<Option<Vec<Scope>>, Unreadable> + Send + Sync>;

/// `SessionStoreOptions`, with what the original takes from its process: the clock, the randomness,
/// the session terms of the environment, and where `console.error` lines go.
pub struct Options {
    pub file: String,
    pub now: Box<dyn Fn() -> f64 + Send>,
    pub entropy: Entropy,
    pub email_scopes: Option<EmailScopes>,
    pub email_scopes_snapshot: Option<Box<dyn Fn() -> Result<EmailScopes, Unreadable> + Send>>,
    pub portal_membership: bool,
    /// Between `membership_changed()` calls, the hot paths recheck email membership at most this often.
    pub recheck_ms: f64,
    pub policy: Policy,
    pub log: Box<dyn FnMut(&str) + Send>,
}

impl Options {
    /// The system's clock and randomness, no sign-in list, the default terms.
    pub fn new(file: impl Into<String>) -> Self {
        Self {
            file: file.into(),
            now: Box::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0.0, |since| since.as_millis() as f64)
            }),
            entropy: system_entropy(),
            email_scopes: None,
            email_scopes_snapshot: None,
            portal_membership: false,
            recheck_ms: 0.0,
            policy: Policy::default(),
            log: Box::new(|line| eprintln!("{line}")),
        }
    }
}

/// What the registry refuses with, in the original's words.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionError {
    /// "Could not establish safe session storage."
    NotEstablished,
    /// "Session registry is closed."
    Closed,
    /// "Could not safely close session storage."
    NotClosed,
    /// A Cloud that is personal opens nothing without admin scope: status 403, code `cloud_personal`.
    Personal(UserError),
    /// "A verified portal identity is required"
    PortalIdentity,
    /// The file could not be written, or the system gave no randomness: the system's own words.
    Io(String),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotEstablished => f.write_str("Could not establish safe session storage."),
            Self::Closed => f.write_str("Session registry is closed."),
            Self::NotClosed => f.write_str("Could not safely close session storage."),
            Self::Personal(refusal) => f.write_str(&refusal.error),
            Self::PortalIdentity => f.write_str("A verified portal identity is required"),
            Self::Io(error) => f.write_str(error),
        }
    }
}

impl std::error::Error for SessionError {}

type Outcome<T> = Result<T, SessionError>;

/// `PairingCode`: an open pairing window.
#[derive(Clone, Debug)]
struct Pairing {
    id: String,
    code_hash: String,
    credential_hash: String,
    scopes: Vec<Scope>,
    label: String,
    created_at: f64,
    expires_at: f64,
    /// Only a browser sign-in redeems it, only by its credential, and a browser sign-in redeems no other.
    browser: bool,
    owner: Option<String>,
    /// A Team Cloud's pairing: the Admin's signed member claim, bound to the session it opens.
    member: Option<TeamMember>,
    /// A code a member made from their own session: when the Admin last vouched for them.
    member_checked_at: Option<f64>,
    /// The session it opens is an access token that lasts exactly this long.
    token_ttl_ms: Option<f64>,
}

/// What `open_pairing` takes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OpenPairing {
    pub scopes: Option<Vec<Scope>>,
    pub label: Option<String>,
    pub ttl_ms: Option<f64>,
    pub token_ttl_ms: Option<f64>,
    pub browser: bool,
    pub owner: Option<String>,
    pub member: Option<TeamMember>,
    pub member_checked_at: Option<f64>,
}

/// What `open_pairing` gives: the only time the code and the credential exist outside a digest.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenedPairing {
    pub id: String,
    pub code: String,
    pub credential: String,
    pub expires_at: f64,
}

/// `PublicPairing`.
#[derive(Clone, Debug, PartialEq)]
pub struct PublicPairing {
    pub id: String,
    pub label: String,
    pub scopes: Vec<Scope>,
    pub created_at: f64,
    pub expires_at: f64,
}

impl PublicPairing {
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".to_owned(), Value::from(self.id.clone()));
        out.insert("label".to_owned(), Value::from(self.label.clone()));
        out.insert("scopes".to_owned(), scopes_value(&self.scopes));
        out.insert("createdAt".to_owned(), js::number(self.created_at));
        out.insert("expiresAt".to_owned(), js::number(self.expires_at));
        Value::Object(out)
    }
}

/// What `exchange` takes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exchange {
    pub code: String,
    pub label: String,
    pub source: String,
    pub fallback_label: Option<String>,
    pub attempt_id: Option<String>,
    pub browser: bool,
}

/// `ExchangeResult`.
#[derive(Clone, Debug, PartialEq)]
pub enum ExchangeResult {
    Opened {
        token: String,
        session: PublicSession,
    },
    /// `code` is what a client branches on, never the words.
    Refused {
        status: u16,
        code: String,
        error: UserError,
    },
}

impl ExchangeResult {
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        match self {
            Self::Opened { token, session } => {
                out.insert("ok".to_owned(), Value::Bool(true));
                out.insert("token".to_owned(), Value::from(token.clone()));
                out.insert("session".to_owned(), session.to_value());
            }
            Self::Refused {
                status,
                code,
                error,
            } => {
                out.insert("ok".to_owned(), Value::Bool(false));
                out.insert("status".to_owned(), Value::from(*status));
                out.insert("code".to_owned(), Value::from(code.clone()));
                error.write_into(&mut out);
            }
        }
        Value::Object(out)
    }
}

/// What `issue` takes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Issue {
    pub label: String,
    pub scopes: Vec<Scope>,
    pub user_id: Option<String>,
    pub email: Option<String>,
}

/// A session just opened: the only time its token exists outside a digest.
#[derive(Clone, Debug, PartialEq)]
pub struct Issued {
    pub token: String,
    pub session: PublicSession,
}

/// `attemptAllowed`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Attempt {
    Allowed,
    Locked { retry_after_ms: f64 },
}

/// A stream ticket just made.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamTicket {
    pub ticket: String,
    pub expires_at: f64,
}

#[derive(Clone, Copy, Debug)]
struct Failure {
    count: u32,
    window_start: f64,
    locked_until: f64,
}

type Failures = IndexMap<String, Failure>;

#[derive(Clone, Debug)]
struct Ticket {
    session_id: String,
    expires_at: f64,
}

#[derive(Clone, Debug)]
struct Replay {
    code_hash: String,
    attempt_id: String,
    browser: bool,
    result: ExchangeResult,
    expires_at: f64,
}

/// What `on_session_issued` and `on_session_revoked` give, to stop listening with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listener(u64);

type IssuedListener = Box<dyn FnMut(&SessionRecord) + Send>;
type RevokedListener = Box<dyn FnMut(&str) + Send>;

/// `SessionRegistry`.
pub struct SessionRegistry {
    sessions: Vec<SessionRecord>,
    pairings: Vec<Pairing>,
    tickets: IndexMap<String, Ticket>,
    failures: Failures,
    code_failures: Failures,
    replays: Vec<Replay>,
    on_revoked: Vec<(Listener, RevokedListener)>,
    on_issued: Vec<(Listener, IssuedListener)>,
    listeners: u64,
    last_seen_writes: HashMap<String, f64>,
    options: Options,
    open_marker: String,
    closed: bool,
    admin_only: Option<UserError>,
    membership_checked_at: f64,
    /// The credentials of a person no longer in the team, for a day, by digest only (memory, never
    /// stored): their page can say why it was signed out.
    left: IndexMap<String, f64>,
}

/// `dirname`.
fn dirname(file: &str) -> String {
    match std::path::Path::new(file).parent() {
        Some(parent) if parent.as_os_str().is_empty() => ".".to_owned(),
        Some(parent) => parent.to_string_lossy().into_owned(),
        None => file.to_owned(),
    }
}

/// `mkdirSync(dir, { recursive: true, mode: 0o700 })`.
fn make_owner_only(dir: &str) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// `writeFileAtomic(path, text, { mode: 0o600 })`: a temp file with the mode on its own inode, synced,
/// renamed over the path, so a reader sees the whole old or the whole new file.
fn write_atomic(path: &str, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut name = [0_u8; 16];
    getrandom::fill(&mut name).map_err(std::io::Error::other)?;
    let tmp = format!("{path}.{}.{}.tmp", std::process::id(), uuid_text(name));
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// `syncDirectory`: Windows exposes no directory fsync, so no power-loss guarantee is claimed there.
fn sync_directory(dir: &str) -> std::io::Result<()> {
    if cfg!(windows) {
        return Ok(());
    }
    std::fs::File::open(dir)?.sync_all()
}

impl SessionRegistry {
    /// Opens the registry on `options.file`. The open marker is written before any stored bearer is
    /// accepted, so a start after an unclean stop sees it and restores no session that has an account.
    pub fn open(options: Options) -> Outcome<Self> {
        let open_marker = format!("{}.open", options.file);
        let unclean = std::path::Path::new(&open_marker).exists();
        let dir = dirname(&options.file);
        make_owner_only(&dir)
            .and_then(|()| write_atomic(&open_marker, OPEN_MARKER_TEXT))
            .and_then(|()| sync_directory(&dir))
            .map_err(|_| SessionError::NotEstablished)?;
        let mut registry = Self {
            sessions: Vec::new(),
            pairings: Vec::new(),
            tickets: IndexMap::new(),
            failures: IndexMap::new(),
            code_failures: IndexMap::new(),
            replays: Vec::new(),
            on_revoked: Vec::new(),
            on_issued: Vec::new(),
            listeners: 0,
            last_seen_writes: HashMap::new(),
            options,
            open_marker,
            closed: false,
            admin_only: None,
            membership_checked_at: f64::NEG_INFINITY,
            left: IndexMap::new(),
        };
        registry.load(!unclean);
        registry.revalidate_email_sessions()?;
        Ok(registry)
    }

    fn now(&self) -> f64 {
        (self.options.now)()
    }

    fn policy(&self) -> Policy {
        self.options.policy
    }

    fn load(&mut self, restore_accounts: bool) {
        // `readFileSync(file, "utf8")`: bytes that are not UTF-8 are read as U+FFFD, never refused.
        let Ok(bytes) = std::fs::read(&self.options.file) else {
            return;
        };
        if let Some(sessions) = read_file(&String::from_utf8_lossy(&bytes)) {
            self.sessions = sessions
                .into_iter()
                .filter(|session| {
                    restore_accounts || (session.email.is_none() && session.user_id.is_none())
                })
                .collect();
        }
    }

    /// Atomic write, owner-only, directory owner-only.
    fn persist(&mut self) -> Outcome<()> {
        if self.closed {
            return Err(SessionError::Closed);
        }
        let dir = dirname(&self.options.file);
        make_owner_only(&dir)
            .and_then(|()| write_atomic(&self.options.file, &write_file(&self.sessions)))
            .and_then(|()| sync_directory(&dir))
            .map_err(|error| SessionError::Io(error.to_string()))
    }

    /// Call after HTTP and stream shutdown. The open marker is never removed before the reduced set
    /// is saved.
    pub fn close(&mut self) -> Outcome<()> {
        if self.closed {
            return Ok(());
        }
        self.revalidate_email_sessions()
            .and_then(|()| self.persist())
            .and_then(|()| {
                std::fs::remove_file(&self.open_marker)
                    .map_err(|error| SessionError::Io(error.to_string()))
            })
            .map_err(|_| SessionError::NotClosed)?;
        self.closed = true;
        Ok(())
    }

    fn log(&mut self, line: &str) {
        (self.options.log)(line);
    }

    fn prune(&mut self) -> Outcome<()> {
        self.recheck_membership()?;
        let now = self.now();
        self.pairings.retain(|pairing| pairing.expires_at > now);
        self.replays.retain(|replay| replay.expires_at > now);
        self.tickets.retain(|_, ticket| ticket.expires_at > now);
        for (failures, policy) in [
            (&mut self.failures, LOCKOUT),
            (&mut self.code_failures, PAIRING_LOCKOUT),
        ] {
            failures.retain(|_, entry| {
                !(entry.locked_until <= now && now - entry.window_start > policy.window_ms)
            });
        }
        let expired: Vec<String> = self
            .sessions
            .iter()
            .filter(|session| session.expires_at <= now)
            .map(|session| session.id.clone())
            .collect();
        if !expired.is_empty() {
            self.sessions.retain(|session| session.expires_at > now);
            for id in &expired {
                self.forget(id);
            }
            if self.persist().is_err() {
                // The heartbeat reaches here through `is_live`, where a write failure must not escape.
                self.log("Could not persist session pruning.");
            }
        }
        Ok(())
    }

    /// Every session opened from now on, by pairing or sign-in.
    pub fn on_session_issued(&mut self, listener: IssuedListener) -> Listener {
        self.listeners += 1;
        self.on_issued.push((Listener(self.listeners), listener));
        Listener(self.listeners)
    }

    pub fn on_session_revoked(&mut self, listener: RevokedListener) -> Listener {
        self.listeners += 1;
        self.on_revoked.push((Listener(self.listeners), listener));
        Listener(self.listeners)
    }

    /// Stops a listener either of the two above added.
    pub fn stop_listening(&mut self, listener: Listener) {
        self.on_issued.retain(|(id, _)| *id != listener);
        self.on_revoked.retain(|(id, _)| *id != listener);
    }

    fn forget(&mut self, session_id: &str) {
        self.last_seen_writes.remove(session_id);
        self.tickets
            .retain(|_, ticket| ticket.session_id != session_id);
        for (_, listener) in &mut self.on_revoked {
            listener(session_id);
        }
    }

    fn issued(&mut self, record: &SessionRecord) {
        for (_, listener) in &mut self.on_issued {
            listener(record);
        }
    }

    /// From now on nothing without admin scope is opened, redeemed, issued or accepted; the caller
    /// revokes stored sessions.
    pub fn require_admin(&mut self, refusal: UserError) {
        self.admin_only = Some(refusal);
    }

    fn personal(&self, scopes: &[Scope]) -> bool {
        self.admin_only.is_some() && !scopes.contains(&Scope::Admin)
    }

    fn refuse_personal(&self, scopes: &[Scope]) -> Outcome<()> {
        match &self.admin_only {
            Some(refusal) if !scopes.contains(&Scope::Admin) => {
                Err(SessionError::Personal(refusal.clone()))
            }
            _ => Ok(()),
        }
    }

    fn entropy_error(error: String) -> SessionError {
        SessionError::Io(error)
    }

    pub fn open_pairing(&mut self, input: OpenPairing) -> Outcome<OpenedPairing> {
        self.prune()?;
        let now = self.now();
        let code = generate_pairing_code(&mut self.options.entropy).map_err(Self::entropy_error)?;
        let credential =
            generate_pairing_credential(&mut self.options.entropy).map_err(Self::entropy_error)?;
        let scopes = match &input.scopes {
            Some(scopes) if !scopes.is_empty() => unique(scopes),
            _ => SCOPES.to_vec(),
        };
        self.refuse_personal(&scopes)?;
        let member = input.member;
        let pairing = Pairing {
            id: random_uuid(&mut self.options.entropy).map_err(Self::entropy_error)?,
            code_hash: sha256_hex(&code),
            credential_hash: sha256_hex(&credential),
            scopes,
            label: js::slice_units(js::trim(input.label.as_deref().unwrap_or("")), 80),
            created_at: now,
            expires_at: now + input.ttl_ms.unwrap_or(PAIRING_CODE_TTL_MS),
            browser: input.browser,
            owner: input
                .owner
                .filter(|owner| input.browser && !owner.is_empty()),
            member_checked_at: input.member_checked_at.filter(|_| member.is_some()),
            token_ttl_ms: input
                .token_ttl_ms
                .filter(|_| !input.browser && member.is_none()),
            member,
        };
        let opened = OpenedPairing {
            id: pairing.id.clone(),
            code,
            credential,
            expires_at: pairing.expires_at,
        };
        self.pairings.push(pairing);
        Ok(opened)
    }

    pub fn open_pairings(&mut self) -> Outcome<Vec<PublicPairing>> {
        self.prune()?;
        Ok(self
            .pairings
            .iter()
            .map(|pairing| PublicPairing {
                id: pairing.id.clone(),
                label: pairing.label.clone(),
                scopes: pairing.scopes.clone(),
                created_at: pairing.created_at,
                expires_at: pairing.expires_at,
            })
            .collect())
    }

    pub fn has_chat_only_access(&mut self) -> Outcome<bool> {
        self.prune()?;
        Ok(self
            .sessions
            .iter()
            .any(|session| !session.scopes.contains(&Scope::Admin))
            || self
                .pairings
                .iter()
                .any(|pairing| !pairing.scopes.contains(&Scope::Admin)))
    }

    /// Only a browser sign-in's 256-bit credential matches, so this consumes nothing and counts toward
    /// no lockout. Gives the owner (when one was named) and when the window closes.
    pub fn preview_browser_sign_in(
        &mut self,
        credential: &str,
    ) -> Outcome<Option<(Option<String>, f64)>> {
        self.prune()?;
        if !is_pairing_credential(credential) {
            return Ok(None);
        }
        let presented = sha256_hex(credential);
        Ok(self
            .pairings
            .iter()
            .find(|pairing| pairing.browser && same_digest(&pairing.credential_hash, &presented))
            .map(|pairing| (pairing.owner.clone(), pairing.expires_at)))
    }

    pub fn cancel_pairing(&mut self, id: &str) -> bool {
        let before = self.pairings.len();
        self.pairings.retain(|pairing| pairing.id != id);
        self.pairings.len() != before
    }

    pub fn failure_sources(&mut self) -> Outcome<Vec<String>> {
        self.prune()?;
        let mut sources: Vec<String> = Vec::new();
        for source in self.failures.keys().chain(self.code_failures.keys()) {
            if !sources.contains(source) {
                sources.push(source.clone());
            }
        }
        Ok(sources)
    }

    /// How long `source` is still locked, when it is.
    fn locked_for(&self, failures: &Failures, source: &str) -> Option<f64> {
        let entry = failures.get(source)?;
        let now = self.now();
        (entry.locked_until > now).then_some(entry.locked_until - now)
    }

    fn record_failure(now: f64, failures: &mut Failures, policy: Lockout, source: &str) {
        let entry = failures.entry(source.to_owned()).or_insert(Failure {
            count: 0,
            window_start: now,
            locked_until: 0.0,
        });
        if now - entry.window_start > policy.window_ms {
            entry.count = 0;
            entry.window_start = now;
        }
        entry.count += 1;
        if entry.count >= policy.failures {
            entry.locked_until = now + policy.lock_ms;
            entry.count = 0;
            entry.window_start = now;
        }
    }

    fn wrong_from_unnamed(&mut self) {
        let now = self.now();
        Self::record_failure(
            now,
            &mut self.code_failures,
            PAIRING_LOCKOUT,
            UNNAMED_SOURCES,
        );
        let locked = self
            .code_failures
            .get(UNNAMED_SOURCES)
            .is_some_and(|entry| entry.locked_until > self.now());
        if !locked {
            return;
        }
        self.pairings.retain(|pairing| pairing.browser);
        self.code_failures.shift_remove(UNNAMED_SOURCES);
    }

    pub fn exchange(&mut self, input: &Exchange) -> Outcome<ExchangeResult> {
        self.prune()?;
        let now = self.now();
        let read =
            pairing_code_rs::port::read_pairing_input(input.code.clone()).unwrap_or(Value::Null);
        let kind = read.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "wrong" {
            let problem = match read.get("problem").and_then(Value::as_str) {
                Some("emailCode") => Some((UserErrorKey::PairEmailCode, "pairing_email_code")),
                Some("oldCode") => Some((UserErrorKey::PairOldCode, "pairing_old_code")),
                Some("scriptKey") => Some((UserErrorKey::PairScriptKey, "pairing_script_key")),
                _ => None,
            };
            if let Some((key, code)) = problem {
                return Ok(ExchangeResult::Refused {
                    status: 400,
                    code: code.to_owned(),
                    error: user_error(key, None),
                });
            }
        }
        // A credential is hashed as presented: normalizing folds 0 to O and 1 to I, which would merge
        // distinct secrets.
        let presented = sha256_hex(&match (kind, read.get(kind).and_then(Value::as_str)) {
            ("credential" | "code", Some(value)) => value.to_owned(),
            _ => pairing_code_rs::port::normalize_pairing_code(input.code.clone())
                .unwrap_or_default(),
        });
        let browser = input.browser;
        let attempt_id = input.attempt_id.as_deref().filter(|id| is_word(id, 8, 64));
        if let Some(attempt_id) = attempt_id
            && let Some(replay) = self.replays.iter().find(|replay| {
                replay.attempt_id == attempt_id
                    && replay.browser == browser
                    && same_digest(&replay.code_hash, &presented)
            })
        {
            return Ok(replay.result.clone());
        }
        let unnamed = unnamed_source(&input.source);
        let locked = if unnamed {
            None
        } else {
            self.locked_for(&self.code_failures, &input.source)
        };
        if let Some(retry_after_ms) = locked {
            let until = now + retry_after_ms;
            return Ok(ExchangeResult::Refused {
                status: 429,
                code: "pairing_too_many".to_owned(),
                error: user_error(
                    UserErrorKey::PairTooMany,
                    Some(vec![
                        ("seconds", js::number((retry_after_ms / 1000.0).ceil())),
                        ("until", js::number(until)),
                        ("time", Value::from(utc_clock(until))),
                    ]),
                ),
            });
        }
        let index = self.pairings.iter().position(|pairing| {
            pairing.browser == browser
                && (same_digest(&pairing.credential_hash, &presented)
                    || (!pairing.browser && same_digest(&pairing.code_hash, &presented)))
        });
        let Some(index) = index else {
            if unnamed {
                self.wrong_from_unnamed();
            } else {
                Self::record_failure(now, &mut self.code_failures, PAIRING_LOCKOUT, &input.source);
            }
            return Ok(ExchangeResult::Refused {
                status: 401,
                code: "pairing_code_wrong".to_owned(),
                error: user_error(UserErrorKey::PairCodeWrong, None),
            });
        };
        let pairing = self.pairings.remove(index);
        self.code_failures.shift_remove(&input.source);
        if self.personal(&pairing.scopes)
            && let Some(refusal) = &self.admin_only
        {
            return Ok(ExchangeResult::Refused {
                status: 403,
                code: "cloud_personal".to_owned(),
                error: refusal.clone(),
            });
        }
        let token = format!(
            "omb_sess_{}",
            random_base64url(&mut self.options.entropy, 32).map_err(Self::entropy_error)?
        );
        let policy = self.policy();
        let checked_at = pairing.member_checked_at.unwrap_or(now);
        let label = [
            Some(input.label.as_str()),
            Some(pairing.label.as_str()),
            input.fallback_label.as_deref(),
        ]
        .into_iter()
        .map(device_label)
        .find(|label| !label.is_empty())
        .unwrap_or_else(|| "Unnamed device".to_owned());
        let mut record = SessionRecord::new(
            random_uuid(&mut self.options.entropy).map_err(Self::entropy_error)?,
            sha256_hex(&token),
            js::slice_units(&label, 80),
            pairing.scopes.clone(),
            now,
            if pairing.member.is_some() {
                team_session_expires_at(checked_at, now + policy.session_ttl_ms)
            } else {
                now + pairing
                    .token_ttl_ms
                    .unwrap_or(policy.session_ttl_ms)
                    .min(policy.session_max_age_ms)
            },
        );
        if pairing.token_ttl_ms.is_some() {
            record.set_token();
        }
        if pairing.browser {
            record.set_cookie_only();
            if let Some(owner) = &pairing.owner {
                record.set_owner(owner.clone());
            }
        }
        if let Some(member) = &pairing.member {
            record.set_email(member.email.clone());
            record.set_team_role(member.role);
            record.set_membership_authority(Authority::Team);
            match pairing.member_checked_at {
                Some(at) => record.set_member_checked_at(at),
                None => self.member_checked(member, now),
            }
        }
        self.sessions.push(record.clone());
        self.last_seen_writes.insert(record.id.clone(), now);
        self.persist()?;
        self.issued(&record);
        let result = ExchangeResult::Opened {
            token,
            session: PublicSession::of(&record, None),
        };
        if let Some(attempt_id) = attempt_id {
            self.replays.push(Replay {
                code_hash: presented,
                attempt_id: attempt_id.to_owned(),
                browser,
                result: result.clone(),
                expires_at: now + EXCHANGE_REPLAY_MS,
            });
        }
        Ok(result)
    }

    /// The Admin vouched for a member just now: the sessions their own codes opened (their phones)
    /// live on another hour. One whose role changed since is left to end.
    fn member_checked(&mut self, member: &TeamMember, now: f64) {
        let policy = self.policy();
        for session in &mut self.sessions {
            if session.member_checked_at.is_none()
                || session.membership_authority != Some(Authority::Team)
                || session.email.as_deref() != Some(member.email.as_str())
                || session.team_role != Some(member.role)
                || session.expires_at <= now
            {
                continue;
            }
            session.set_member_checked_at(now);
            session.expires_at = session.expires_at.max(team_session_expires_at(
                now,
                (now + policy.session_ttl_ms).min(session.created_at + policy.session_max_age_ms),
            ));
        }
    }

    /// The team members the roster check asks about: those with a session used within the last hour
    /// (never a script's token or a move-in sign-in). At most `max` people, the soonest to end first.
    pub fn members_to_vouch(&mut self, max: usize) -> Outcome<Vec<String>> {
        self.prune()?;
        let now = self.now();
        let mut soonest: IndexMap<String, f64> = IndexMap::new();
        for session in &self.sessions {
            if !vouchable(session, now) {
                continue;
            }
            let Some(email) = &session.email else {
                continue;
            };
            let ends = soonest.entry(email.clone()).or_insert(f64::INFINITY);
            *ends = ends.min(session.expires_at);
        }
        let mut members: Vec<(String, f64)> = soonest.into_iter().collect();
        members.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        Ok(members
            .into_iter()
            .take(max)
            .map(|(email, _)| email)
            .collect())
    }

    /// The Admin's roster check found this member in the team at `role` just now. Their sessions at
    /// another role end. Each of their sessions at that role that was used within the hour, phones
    /// included, ends no later than an hour after its last use.
    pub fn vouch_member(&mut self, email: &str, role: TeamRole) -> Outcome<()> {
        let address = js::trim(email).to_lowercase();
        let now = self.now();
        self.revoke_member(&address, Some(role))?;
        let policy = self.policy();
        let mut changed = false;
        for session in &mut self.sessions {
            if session.email.as_deref() != Some(address.as_str())
                || session.team_role != Some(role)
                || !vouchable(session, now)
            {
                continue;
            }
            if session.member_checked_at.is_some() {
                session.set_member_checked_at(now);
            } else {
                session.set_vouched_at(now);
            }
            let next = team_session_expires_at(
                now,
                (now + policy.session_ttl_ms).min(session.created_at + policy.session_max_age_ms),
            )
            .min(session.last_seen_at + TEAM_ACTIVE_MS);
            if next > session.expires_at {
                session.expires_at = next;
                changed = true;
            }
        }
        if changed {
            self.persist()?;
        }
        Ok(())
    }

    pub fn issue(&mut self, input: Issue) -> Outcome<Issued> {
        self.issue_account(input, None)
    }

    /// The one sign-in that moves `bot` in for this team member, as long-lived as their own team
    /// session. Only the caller's own team session may ask for it.
    pub fn issue_move_in(
        &mut self,
        label: &str,
        email: &str,
        team_role: TeamRole,
        bot: &str,
    ) -> Outcome<Issued> {
        self.prune()?;
        let now = self.now();
        let token = format!(
            "omb_sess_{}",
            random_base64url(&mut self.options.entropy, 32).map_err(Self::entropy_error)?
        );
        let label = Some(device_label(Some(label)))
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| "Moving a bot in".to_owned());
        let mut record = SessionRecord::new(
            random_uuid(&mut self.options.entropy).map_err(Self::entropy_error)?,
            sha256_hex(&token),
            js::slice_units(&label, 80),
            SCOPES.to_vec(),
            now,
            team_session_expires_at(now, now + self.policy().session_ttl_ms),
        );
        record.set_email(email.to_owned());
        record.set_team_role(team_role);
        record.set_membership_authority(Authority::Team);
        record.set_move_in(bot.to_owned());
        self.opened(record, token)
    }

    /// A new session takes its place in the registry and the file, and is told to who listens.
    fn opened(&mut self, record: SessionRecord, token: String) -> Outcome<Issued> {
        self.sessions.push(record.clone());
        self.last_seen_writes
            .insert(record.id.clone(), record.created_at);
        self.persist()?;
        self.issued(&record);
        Ok(Issued {
            token,
            session: PublicSession::of(&record, None),
        })
    }

    /// Ends every sign-in that moves `bot` in: the bot arrived.
    pub fn revoke_move_ins(&mut self, bot: &str) -> Outcome<usize> {
        let ended: Vec<String> = self
            .sessions
            .iter()
            .filter(|session| session.move_in.as_deref() == Some(bot))
            .map(|session| session.id.clone())
            .collect();
        if ended.is_empty() {
            return Ok(0);
        }
        self.sessions
            .retain(|session| session.move_in.as_deref() != Some(bot));
        for id in &ended {
            self.forget(id);
        }
        self.persist()?;
        Ok(ended.len())
    }

    /// Call only after consuming a verified, workspace-bound PKCE grant; no HTTP route accepts this
    /// marker as input.
    pub fn issue_portal(
        &mut self,
        email: &str,
        grant: &str,
        scopes: Vec<Scope>,
    ) -> Outcome<Issued> {
        if !is_word(grant, 43, 43) || email.is_empty() {
            return Err(SessionError::PortalIdentity);
        }
        self.issue_account(
            Issue {
                label: "Hosted workspace".to_owned(),
                email: Some(email.to_owned()),
                user_id: Some(format!("portal:{grant}")),
                scopes,
            },
            Some(Authority::Portal),
        )
    }

    fn issue_account(&mut self, input: Issue, authority: Option<Authority>) -> Outcome<Issued> {
        self.refuse_personal(&input.scopes)?;
        self.prune()?;
        let now = self.now();
        let token = format!(
            "omb_sess_{}",
            random_base64url(&mut self.options.entropy, 32).map_err(Self::entropy_error)?
        );
        let policy = self.policy();
        let label = Some(device_label(Some(&input.label)))
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| "Unnamed device".to_owned());
        let mut record = SessionRecord::new(
            random_uuid(&mut self.options.entropy).map_err(Self::entropy_error)?,
            sha256_hex(&token),
            js::slice_units(&label, 80),
            unique(&input.scopes),
            now,
            now + policy.session_ttl_ms.min(policy.session_max_age_ms),
        );
        if let Some(user_id) = input.user_id.filter(|user_id| !user_id.is_empty()) {
            record.set_user_id(user_id);
        }
        if let Some(email) = input.email.filter(|email| !email.is_empty()) {
            record.set_email(email);
        }
        if let Some(authority) = authority {
            record.set_membership_authority(authority);
        }
        self.opened(record, token)
    }

    pub fn attempt_allowed(&self, source: &str) -> Attempt {
        match self.locked_for(&self.failures, source) {
            Some(retry_after_ms) => Attempt::Locked { retry_after_ms },
            None => Attempt::Allowed,
        }
    }

    pub fn note_failure(&mut self, source: &str) {
        let now = self.now();
        Self::record_failure(now, &mut self.failures, LOCKOUT, source);
    }

    pub fn clear_failures(&mut self, source: &str) {
        self.failures.shift_remove(source);
    }

    /// The sign-in lists may have changed: the next `recheck_membership()` reads them.
    pub fn membership_changed(&mut self) {
        self.membership_checked_at = f64::NEG_INFINITY;
    }

    /// `revalidate_email_sessions()`, unless one ran within `recheck_ms` and `membership_changed()`
    /// has not been called since.
    pub fn recheck_membership(&mut self) -> Outcome<()> {
        if self.now() - self.membership_checked_at < self.options.recheck_ms {
            return Ok(());
        }
        self.revalidate_email_sessions()
    }

    /// Email membership is live: losing any scope revokes the token and its streams; promotions never
    /// widen existing credentials.
    pub fn revalidate_email_sessions(&mut self) -> Outcome<()> {
        if self.closed {
            return Err(SessionError::Closed);
        }
        self.membership_checked_at = self.now();
        // A team session's membership is the Admin's signed claim, checked at each pairing, never the
        // sign-in list.
        let portal = self.options.portal_membership;
        let eligible = |session: &SessionRecord| {
            session.email.is_some()
                && session.membership_authority != Some(Authority::Team)
                && !(portal && session.membership_authority == Some(Authority::Portal))
        };
        if !self.sessions.iter().any(eligible) {
            return Ok(());
        }
        let resolve = match &self.options.email_scopes_snapshot {
            // Never fall back to stale membership after a failed snapshot.
            Some(snapshot) => snapshot().ok(),
            None => self.options.email_scopes.clone(),
        };
        let revoked: Vec<String> = self
            .sessions
            .iter()
            .filter(|session| eligible(session))
            .filter(|session| {
                let email = session.email.as_deref().unwrap_or("");
                match resolve.as_ref().map(|resolve| resolve(email)) {
                    Some(Ok(Some(allowed))) => {
                        session.scopes.iter().any(|scope| !allowed.contains(scope))
                    }
                    // Missing or unreadable membership must fail closed.
                    Some(Ok(None)) | Some(Err(Unreadable)) | None => true,
                }
            })
            .map(|session| session.id.clone())
            .collect();
        if revoked.is_empty() {
            return Ok(());
        }
        self.sessions
            .retain(|session| !revoked.contains(&session.id));
        for id in &revoked {
            self.forget(id);
        }
        if self.persist().is_err() {
            // Revocation holds in memory and streams close; the open marker stops old bearers reviving
            // after an unclean restart.
            self.log("Could not persist email session revocation.");
        }
        Ok(())
    }

    pub fn authenticate(&mut self, token: Option<&str>) -> Outcome<Option<SessionRecord>> {
        let Some(token) = token.filter(|token| !token.is_empty()) else {
            return Ok(None);
        };
        self.recheck_membership()?;
        let hash = sha256_hex(token);
        let now = self.now();
        let Some(index) = self
            .sessions
            .iter()
            .position(|session| same_digest(&session.token_hash, &hash))
        else {
            return Ok(None);
        };
        if self.sessions[index].expires_at <= now || self.personal(&self.sessions[index].scopes) {
            return Ok(None);
        }
        let id = self.sessions[index].id.clone();
        let last_write = self.last_seen_writes.get(&id).copied().unwrap_or(0.0);
        if now - last_write >= LAST_SEEN_WRITE_INTERVAL_MS {
            self.sessions[index].last_seen_at = now;
            self.last_seen_writes.insert(id, now);
            self.persist()?;
        }
        Ok(Some(self.sessions[index].clone()))
    }

    /// Call only after origin and scope checks pass; never revives an expired session.
    pub fn renew(&mut self, session_id: &str) -> Outcome<bool> {
        self.recheck_membership()?;
        let now = self.now();
        let policy = self.policy();
        let Some(record) = self
            .sessions
            .iter_mut()
            .find(|session| session.id == session_id)
        else {
            return Ok(false);
        };
        if record.expires_at <= now || record.token {
            return Ok(false);
        }
        if record.expires_at - now > policy.renew_when_left_ms() {
            return Ok(false);
        }
        let proposed =
            (now + policy.session_ttl_ms).min(record.created_at + policy.session_max_age_ms);
        let next = if record.membership_authority == Some(Authority::Team) {
            team_session_expires_at(
                record
                    .member_checked_at
                    .unwrap_or(record.created_at)
                    .max(record.vouched_at.unwrap_or(0.0)),
                proposed,
            )
        } else {
            proposed
        };
        if next <= record.expires_at {
            return Ok(false);
        }
        record.expires_at = next;
        record.last_seen_at = now;
        self.last_seen_writes.insert(session_id.to_owned(), now);
        self.persist()?;
        Ok(true)
    }

    pub fn is_live(&mut self, session_id: &str) -> Outcome<bool> {
        self.prune()?;
        Ok(self
            .sessions
            .iter()
            .any(|session| session.id == session_id && !self.personal(&session.scopes)))
    }

    /// Current in-memory copy of a session by id, without pruning or rechecking membership. Used by
    /// `resolve_request_auth` after `renew()` so the returned record reflects updated `expires_at`
    /// and `last_seen_at`, matching JavaScript's in-place object mutation.
    pub(crate) fn snapshot(&self, session_id: &str) -> Option<SessionRecord> {
        self.sessions
            .iter()
            .find(|session| session.id == session_id)
            .cloned()
    }

    /// A live session by id: what a paired phone with no stream open may still be shown.
    pub fn record(&mut self, session_id: &str) -> Outcome<Option<SessionRecord>> {
        self.prune()?;
        let now = self.now();
        Ok(self
            .sessions
            .iter()
            .find(|session| {
                session.id == session_id
                    && session.expires_at > now
                    && !self.personal(&session.scopes)
            })
            .cloned())
    }

    /// `person_name` names each device's person, so the device list can lead with it.
    pub fn list(
        &mut self,
        person_name: Option<&dyn Fn(&SessionRecord) -> String>,
    ) -> Outcome<Vec<PublicSession>> {
        self.prune()?;
        Ok(self
            .sessions
            .iter()
            .map(|record| PublicSession::of(record, person_name))
            .collect())
    }

    /// The stored digest of each live bearer session among `ids`, as (id, digest): the phone relay
    /// derives a phone's keys from it.
    pub fn bearer_digests(&mut self, ids: &[String]) -> Outcome<Vec<(String, String)>> {
        self.prune()?;
        Ok(self
            .sessions
            .iter()
            .filter(|session| {
                ids.contains(&session.id) && !session.cookie_only && !self.personal(&session.scopes)
            })
            .map(|session| (session.id.clone(), session.token_hash.clone()))
            .collect())
    }

    /// The credential digests of the newest open pairing windows a device may redeem (never a browser
    /// sign-in's).
    pub fn pairing_digests(&mut self, max: usize) -> Outcome<Vec<String>> {
        self.prune()?;
        let mut open: Vec<&Pairing> = self
            .pairings
            .iter()
            .filter(|pairing| !pairing.browser)
            .collect();
        open.sort_by(|a, b| {
            b.created_at
                .partial_cmp(&a.created_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(open
            .into_iter()
            .take(max)
            .map(|pairing| pairing.credential_hash.clone())
            .collect())
    }

    /// The live sessions a Team Cloud member's own codes opened: their phones. Never an Admin-signed
    /// pairing (an app).
    pub fn member_phones(&mut self) -> Outcome<Vec<PublicSession>> {
        self.prune()?;
        Ok(self
            .sessions
            .iter()
            .filter(|session| {
                session.membership_authority == Some(Authority::Team)
                    && session.member_checked_at.is_some()
            })
            .map(|record| PublicSession::of(record, None))
            .collect())
    }

    /// Every code a member made for a phone stops working, and every phone such a code opened signs
    /// out. Never an Admin-signed pairing (an app).
    pub fn close_member_phones(&mut self) -> Outcome<usize> {
        self.pairings
            .retain(|pairing| !(pairing.member.is_some() && pairing.member_checked_at.is_some()));
        let mut closed = 0;
        for phone in self.member_phones()? {
            if self.revoke(&phone.id)? {
                closed += 1;
            }
        }
        Ok(closed)
    }

    fn note_left(&mut self, address: &str) {
        let now = self.now();
        self.left.retain(|_, until| *until > now);
        for session in &self.sessions {
            if session.membership_authority == Some(Authority::Team)
                && session
                    .email
                    .as_ref()
                    .is_some_and(|email| email.to_lowercase() == address)
                && self.left.len() < 5_000
            {
                self.left
                    .insert(session.token_hash.clone(), now + 86_400_000.0);
            }
        }
    }

    /// Whether this credential's session ended because its person is no longer in the team.
    pub fn left_team(&self, token: &str) -> bool {
        self.left
            .get(&sha256_hex(token))
            .is_some_and(|until| *until > self.now())
    }

    /// Remote access turned off on a Team Cloud: every User's browser sign-in signs out. An Owner's
    /// and an Admin's stay.
    pub fn close_member_browsers(&mut self) -> Outcome<usize> {
        self.prune()?;
        let ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|session| {
                session.membership_authority == Some(Authority::Team)
                    && session.cookie_only
                    && session.team_role == Some(TeamRole::Member)
            })
            .map(|session| session.id.clone())
            .collect();
        let mut closed = 0;
        for id in ids {
            if self.revoke(&id)? {
                closed += 1;
            }
        }
        Ok(closed)
    }

    /// A person who left a Team Cloud: every session of theirs (app windows, phones) ends now, and no
    /// open code of theirs can open another. With `keep_role` (the Admin vouched for them at that
    /// role), only those at another role end. Gives how many sessions ended.
    pub fn revoke_member(&mut self, email: &str, keep_role: Option<TeamRole>) -> Outcome<usize> {
        let address = js::trim(email).to_lowercase();
        if keep_role.is_none() {
            self.note_left(&address);
        }
        self.pairings.retain(|pairing| match &pairing.member {
            Some(member) => {
                member.email.to_lowercase() != address || Some(member.role) == keep_role
            }
            None => true,
        });
        let ended: Vec<String> = self
            .sessions
            .iter()
            .filter(|session| {
                session.membership_authority == Some(Authority::Team)
                    && session
                        .email
                        .as_ref()
                        .is_some_and(|email| email.to_lowercase() == address)
                    && (keep_role.is_none() || session.team_role != keep_role)
            })
            .map(|session| session.id.clone())
            .collect();
        for id in &ended {
            self.revoke(id)?;
        }
        Ok(ended.len())
    }

    pub fn revoke(&mut self, id: &str) -> Outcome<bool> {
        let before = self.sessions.len();
        self.sessions.retain(|session| session.id != id);
        if self.sessions.len() == before {
            return Ok(false);
        }
        self.forget(id);
        self.persist()?;
        Ok(true)
    }

    pub fn issue_stream_ticket(&mut self, session_id: &str) -> Outcome<StreamTicket> {
        self.prune()?;
        let mut mine: Vec<(String, f64)> = self
            .tickets
            .iter()
            .filter(|(_, ticket)| ticket.session_id == session_id)
            .map(|(hash, ticket)| (hash.clone(), ticket.expires_at))
            .collect();
        mine.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        let spare = mine
            .len()
            .saturating_sub(MAX_STREAM_TICKETS_PER_SESSION - 1);
        for (hash, _) in mine.iter().take(spare) {
            self.tickets.shift_remove(hash);
        }
        let ticket = format!(
            "omb_tick_{}",
            random_base64url(&mut self.options.entropy, 24).map_err(Self::entropy_error)?
        );
        let expires_at = self.now() + STREAM_TICKET_TTL_MS;
        self.tickets.insert(
            sha256_hex(&ticket),
            Ticket {
                session_id: session_id.to_owned(),
                expires_at,
            },
        );
        Ok(StreamTicket { ticket, expires_at })
    }

    /// Whose a stream ticket is, without spending it.
    pub fn ticket_owner(&self, ticket: &str) -> Option<String> {
        self.tickets
            .get(&sha256_hex(ticket))
            .filter(|entry| entry.expires_at > self.now())
            .map(|entry| entry.session_id.clone())
    }

    pub fn redeem_stream_ticket(&mut self, ticket: &str) -> Outcome<Option<SessionRecord>> {
        self.prune()?;
        let Some(entry) = self.tickets.shift_remove(&sha256_hex(ticket)) else {
            return Ok(None);
        };
        let now = self.now();
        Ok(self
            .sessions
            .iter()
            .find(|session| session.id == entry.session_id)
            .filter(|record| record.expires_at > now && !self.personal(&record.scopes))
            .cloned())
    }
}

/// `[...new Set(scopes)]`.
fn unique(scopes: &[Scope]) -> Vec<Scope> {
    let mut out = Vec::new();
    for scope in scopes {
        if !out.contains(scope) {
            out.push(*scope);
        }
    }
    out
}

/// A team session the roster check may keep: live, used within the last hour, and not a token or a
/// move-in sign-in.
fn vouchable(session: &SessionRecord, now: f64) -> bool {
    session.membership_authority == Some(Authority::Team)
        && session
            .email
            .as_ref()
            .is_some_and(|email| !email.is_empty())
        && !session.token
        && session.move_in.as_ref().is_none_or(String::is_empty)
        && session.expires_at > now
        && now - session.last_seen_at <= TEAM_ACTIVE_MS
}
