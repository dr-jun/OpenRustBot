//! The session registry driven by a scenario, one JSON line per step: what `scripts/sessions-diff.sh`
//! runs beside the original's registry (`scripts/sessions-original.mjs`, the same steps, the same
//! lines). A test tool, not part of the app.
//!
//!   sessions <scenario.json> <phase> <dir>
//!
//! A scenario is a clock, the options of a registry and phases of steps. Each phase is one process: a
//! phase that ends without `close` is a server that stopped uncleanly. What a later phase needs of an
//! earlier one (the clock, what steps saved, which random values were seen) is in `<dir>/state.json`,
//! so the phases of one scenario can be run by this tool and the original's in turn, on one
//! `<dir>/data/sessions.json`.
//!
//! Random values (codes, credentials, tokens, ids, tickets) are replaced in the lines by the order
//! they were first seen in, and only when they have the shape they must have.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use auth_rs::{
    Attempt, EmailScopes, Exchange, Issue, OpenPairing, Options, Policy, PublicSession, Scope,
    SessionError, SessionRecord, SessionRegistry, TeamMember, TeamRole, Unreadable, UserError, js,
};
use serde_json::{Map, Value, json};

/// What the registry's clock, sign-in list and listeners share with the steps.
struct Shared {
    now: f64,
    membership: Value,
    snapshot: String,
    issued: Vec<Value>,
    revoked: Vec<Value>,
    logs: Vec<Value>,
}

fn lock(shared: &Arc<Mutex<Shared>>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A step that ends in a refusal of the registry's, or in a fault of the scenario itself.
enum Thrown {
    Refused(Value),
    Scenario(String),
}

impl From<SessionError> for Thrown {
    fn from(error: SessionError) -> Self {
        let mut out = Map::new();
        match &error {
            SessionError::Io(_) => {
                out.insert("io".to_owned(), Value::Bool(true));
            }
            SessionError::Personal(refusal) => {
                out.insert("message".to_owned(), Value::from(refusal.error.clone()));
                out.insert("status".to_owned(), Value::from(403));
                out.insert("code".to_owned(), Value::from("cloud_personal"));
                out.insert(
                    "errorKey".to_owned(),
                    Value::from(refusal.error_key.clone()),
                );
                if let Some(params) = &refusal.error_params {
                    out.insert("errorParams".to_owned(), Value::Object(params.clone()));
                }
            }
            _ => {
                out.insert("message".to_owned(), Value::from(error.to_string()));
            }
        }
        Self::Refused(Value::Object(out))
    }
}

type Step = Result<Value, Thrown>;

struct Harness {
    scenario: Value,
    dir: String,
    shared: Arc<Mutex<Shared>>,
    vars: Map<String, Value>,
    aliases: Vec<(String, String)>,
    counts: Map<String, Value>,
    registry: Option<SessionRegistry>,
    policy: Policy,
}

fn lookup(table: &Value, email: &str) -> Result<Option<Vec<Scope>>, Unreadable> {
    match table.get(email) {
        Some(Value::String(text)) if text == "throw" => Err(Unreadable),
        Some(Value::Array(scopes)) => Ok(Some(scopes_of(scopes))),
        _ => Ok(None),
    }
}

fn scopes_of(scopes: &[Value]) -> Vec<Scope> {
    scopes
        .iter()
        .filter_map(|scope| scope.as_str().and_then(Scope::parse))
        .collect()
}

fn text(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn need(args: &Value, key: &str) -> Result<String, Thrown> {
    text(args, key).ok_or_else(|| Thrown::Scenario(format!("a step needs the text `{key}`")))
}

fn number(args: &Value, key: &str) -> Option<f64> {
    args.get(key).and_then(Value::as_f64)
}

fn role(args: &Value, key: &str) -> Option<TeamRole> {
    args.get(key)
        .and_then(Value::as_str)
        .and_then(TeamRole::parse)
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => *byte == b'-',
            14 => *byte == b'4',
            19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

fn is_base64url(value: &str, prefix: &str, length: usize) -> bool {
    value.strip_prefix(prefix).is_some_and(|rest| {
        rest.len() == length
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    })
}

fn is_code(value: &str) -> bool {
    value.len() == 12
        && value
            .chars()
            .all(|c| "23456789ABCDEFGHJKLMNPQRSTUVWXYZ".contains(c))
}

fn mode_of(path: &str) -> Value {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).map_or(Value::Null, |metadata| {
            Value::from(format!("{:o}", metadata.permissions().mode() & 0o777))
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Value::Null
    }
}

fn session_view(session: &Value) -> PublicSession {
    PublicSession {
        id: String::new(),
        label: String::new(),
        scopes: session
            .get("scopes")
            .and_then(Value::as_array)
            .map(|scopes| scopes_of(scopes))
            .unwrap_or_default(),
        created_at: 0.0,
        last_seen_at: 0.0,
        expires_at: 0.0,
        email: text(session, "email"),
        owner: None,
        team_role: None,
        token: session.get("token") == Some(&Value::Bool(true)),
        person: None,
    }
}

fn issued_value(token: &str, session: &PublicSession) -> Value {
    json!({ "token": token, "session": session.to_value() })
}

fn record_value(record: Option<SessionRecord>) -> Value {
    record.map_or(Value::Null, |record| record.to_value())
}

fn sessions_value(sessions: &[PublicSession]) -> Value {
    Value::Array(sessions.iter().map(PublicSession::to_value).collect())
}

impl Harness {
    fn data_dir(&self) -> String {
        format!("{}/data", self.dir)
    }

    fn file(&self) -> String {
        format!("{}/data/sessions.json", self.dir)
    }

    fn registry(&mut self) -> Result<&mut SessionRegistry, Thrown> {
        self.registry
            .as_mut()
            .ok_or_else(|| Thrown::Scenario("no registry is open".to_owned()))
    }

    fn resolve(&self, expression: &str) -> Result<Value, Thrown> {
        let mut parts = expression.split('|');
        let path = parts.next().unwrap_or("");
        let mut keys = path.split('.');
        let name = keys.next().unwrap_or("");
        let mut value = self
            .vars
            .get(name)
            .ok_or_else(|| Thrown::Scenario(format!("no variable {name}")))?;
        for key in keys {
            value = match value {
                Value::Array(items) => key.parse::<usize>().ok().and_then(|at| items.get(at)),
                other => other.get(key),
            }
            .ok_or_else(|| Thrown::Scenario(format!("nothing at {expression}")))?;
        }
        let mut value = value.clone();
        for filter in parts {
            let text = value.as_str().unwrap_or("").to_owned();
            value = Value::from(match filter {
                "lower" => text.to_lowercase(),
                "upper" => text.to_uppercase(),
                "sha256" => auth_rs::sha256_hex(&text),
                "format" => text
                    .chars()
                    .collect::<Vec<char>>()
                    .chunks(4)
                    .map(|chunk| chunk.iter().collect::<String>())
                    .collect::<Vec<String>>()
                    .join("-"),
                other => return Err(Thrown::Scenario(format!("no filter {other}"))),
            });
        }
        Ok(value)
    }

    /// A step with each `${name.path|filter}` replaced by what an earlier step saved.
    fn fill(&self, value: &Value) -> Result<Value, Thrown> {
        Ok(match value {
            Value::String(text) => {
                if let Some(whole) = text
                    .strip_prefix("${")
                    .and_then(|rest| rest.strip_suffix('}'))
                    .filter(|inner| !inner.contains('}'))
                {
                    return self.resolve(whole);
                }
                let mut out = String::new();
                let mut rest = text.as_str();
                while let Some(open) = rest.find("${") {
                    let Some(close) = rest[open..].find('}') else {
                        break;
                    };
                    out.push_str(&rest[..open]);
                    match self.resolve(&rest[open + 2..open + close])? {
                        Value::String(text) => out.push_str(&text),
                        Value::Number(number) => {
                            out.push_str(&js::number_text(number.as_f64().unwrap_or(f64::NAN)));
                        }
                        other => out.push_str(&js::stringify(&other)),
                    }
                    rest = &rest[open + close + 1..];
                }
                out.push_str(rest);
                Value::from(out)
            }
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| self.fill(item))
                    .collect::<Result<_, _>>()?,
            ),
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(key, value)| Ok((key.clone(), self.fill(value)?)))
                    .collect::<Result<_, Thrown>>()?,
            ),
            other => other.clone(),
        })
    }

    fn alias(&mut self, kind: &str, raw: Option<&str>, shaped: fn(&str) -> bool, digest: bool) {
        let Some(raw) = raw.filter(|raw| shaped(raw)) else {
            return;
        };
        if self.aliases.iter().any(|(seen, _)| seen == raw) {
            return;
        }
        let count = self.counts.get(kind).and_then(Value::as_u64).unwrap_or(0) + 1;
        self.counts.insert(kind.to_owned(), Value::from(count));
        self.aliases
            .push((raw.to_owned(), format!("<{kind}:{count}>")));
        if digest {
            self.aliases
                .push((auth_rs::sha256_hex(raw), format!("<{kind}:{count}:sha256>")));
        }
    }

    fn remember(&mut self, op: &str, out: &Value) {
        let at = |path: &[&str]| -> Option<String> {
            path.iter()
                .try_fold(out, |value, key| value.get(key))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        match op {
            "openPairing" => {
                self.alias("pairing", at(&["id"]).as_deref(), is_uuid, false);
                self.alias("code", at(&["code"]).as_deref(), is_code, false);
                self.alias(
                    "credential",
                    at(&["credential"]).as_deref(),
                    |value| is_base64url(value, "omb_pair_", 43),
                    true,
                );
            }
            "exchange" | "issue" | "issueMoveIn" | "issuePortal" => {
                self.alias(
                    "token",
                    at(&["token"]).as_deref(),
                    |value| is_base64url(value, "omb_sess_", 43),
                    true,
                );
                self.alias("session", at(&["session", "id"]).as_deref(), is_uuid, false);
            }
            "issueStreamTicket" => self.alias(
                "ticket",
                at(&["ticket"]).as_deref(),
                |value| is_base64url(value, "omb_tick_", 32),
                true,
            ),
            _ => {}
        }
    }

    fn open(&mut self) -> Step {
        let options_of = self.scenario.get("options").cloned().unwrap_or(Value::Null);
        let mut options = Options::new(self.file());
        options.policy = self.policy;
        options.portal_membership = options_of.get("portalMembership") == Some(&Value::Bool(true));
        options.recheck_ms = number(&options_of, "recheckMs").unwrap_or(0.0);
        let shared = self.shared.clone();
        options.now = Box::new(move || lock(&shared).now);
        let shared = self.shared.clone();
        options.log = Box::new(move |line| lock(&shared).logs.push(Value::from(line)));
        let (listed, snapshot) = {
            let state = lock(&self.shared);
            (!state.membership.is_null(), state.snapshot != "none")
        };
        if listed {
            let shared = self.shared.clone();
            options.email_scopes = Some(Arc::new(move |email: &str| {
                lookup(&lock(&shared).membership, email)
            }));
        }
        if snapshot {
            let shared = self.shared.clone();
            options.email_scopes_snapshot = Some(Box::new(move || {
                let state = lock(&shared);
                if state.snapshot == "throw" {
                    return Err(Unreadable);
                }
                let copy = state.membership.clone();
                let resolver: EmailScopes = Arc::new(move |email: &str| lookup(&copy, email));
                Ok(resolver)
            }));
        }
        let mut registry = SessionRegistry::open(options)?;
        let shared = self.shared.clone();
        registry.on_session_issued(Box::new(move |record| {
            let mut seen = Map::new();
            seen.insert("id".to_owned(), Value::from(record.id.clone()));
            seen.insert(
                "scopes".to_owned(),
                Value::Array(
                    record
                        .scopes
                        .iter()
                        .map(|scope| Value::from(scope.as_str()))
                        .collect(),
                ),
            );
            if let Some(email) = &record.email {
                seen.insert("email".to_owned(), Value::from(email.clone()));
            }
            if let Some(role) = record.team_role {
                seen.insert("teamRole".to_owned(), Value::from(role.as_str()));
            }
            if let Some(authority) = record.membership_authority {
                seen.insert(
                    "membershipAuthority".to_owned(),
                    Value::from(authority.as_str()),
                );
            }
            lock(&shared).issued.push(Value::Object(seen));
        }));
        let shared = self.shared.clone();
        registry.on_session_revoked(Box::new(move |id| {
            lock(&shared).revoked.push(Value::from(id));
        }));
        self.registry = Some(registry);
        Ok(Value::Bool(true))
    }

    fn file_view(&self) -> Value {
        let file = self.file();
        let marker = format!("{file}.open");
        let read = |path: &str| {
            std::fs::read(path).map_or(Value::Null, |bytes| {
                Value::from(String::from_utf8_lossy(&bytes).into_owned())
            })
        };
        let temps = std::fs::read_dir(self.data_dir()).map_or(0, |entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                .count()
        });
        json!({
            "text": read(&file),
            "mode": mode_of(&file),
            "marker": read(&marker),
            "markerMode": mode_of(&marker),
            "dirMode": mode_of(&self.data_dir()),
            "temps": temps,
        })
    }

    fn step(&mut self, op: &str, a: &Value) -> Step {
        let scenario = |error: std::io::Error| Thrown::Scenario(error.to_string());
        Ok(match op {
            "open" => return self.open(),
            "drop" => {
                self.registry = None;
                Value::Null
            }
            "advance" => {
                let mut state = lock(&self.shared);
                state.now += number(a, "ms").unwrap_or(0.0);
                js::number(state.now)
            }
            "membership" => {
                let mut state = lock(&self.shared);
                if let Some(table) = a.get("table") {
                    state.membership = table.clone();
                }
                if let Some(snapshot) = text(a, "snapshot") {
                    state.snapshot = snapshot;
                }
                Value::Null
            }
            "file" => self.file_view(),
            "say" => a.get("value").cloned().unwrap_or(Value::Null),
            "plant" => {
                std::fs::create_dir_all(self.data_dir()).map_err(scenario)?;
                std::fs::write(self.file(), need(a, "text")?).map_err(scenario)?;
                Value::Null
            }
            "plantMarker" => {
                std::fs::create_dir_all(self.data_dir()).map_err(scenario)?;
                std::fs::write(
                    format!("{}.open", self.file()),
                    "Session registry is open.\n",
                )
                .map_err(scenario)?;
                Value::Null
            }
            "removeMarker" => {
                std::fs::remove_file(format!("{}.open", self.file())).map_err(scenario)?;
                Value::Null
            }
            "chmodDir" => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = u32::from_str_radix(&need(a, "mode")?, 8)
                        .map_err(|error| Thrown::Scenario(error.to_string()))?;
                    std::fs::set_permissions(
                        self.data_dir(),
                        std::fs::Permissions::from_mode(mode),
                    )
                    .map_err(scenario)?;
                }
                Value::Null
            }
            "openPairing" => {
                let input = a.get("input").cloned().unwrap_or(Value::Null);
                let opened = self.registry()?.open_pairing(OpenPairing {
                    scopes: input
                        .get("scopes")
                        .and_then(Value::as_array)
                        .map(|scopes| scopes_of(scopes)),
                    label: text(&input, "label"),
                    ttl_ms: number(&input, "ttlMs"),
                    token_ttl_ms: number(&input, "tokenTtlMs"),
                    browser: input.get("browser") == Some(&Value::Bool(true)),
                    owner: text(&input, "owner"),
                    member: input.get("member").and_then(|member| {
                        Some(TeamMember {
                            email: text(member, "email")?,
                            role: role(member, "role")?,
                        })
                    }),
                    member_checked_at: number(&input, "memberCheckedAt"),
                })?;
                json!({
                    "id": opened.id,
                    "code": opened.code,
                    "credential": opened.credential,
                    "expiresAt": js::number(opened.expires_at),
                })
            }
            "openPairings" => Value::Array(
                self.registry()?
                    .open_pairings()?
                    .iter()
                    .map(auth_rs::PublicPairing::to_value)
                    .collect(),
            ),
            "hasChatOnlyAccess" => Value::Bool(self.registry()?.has_chat_only_access()?),
            "previewBrowserSignIn" => {
                let credential = need(a, "credential")?;
                match self.registry()?.preview_browser_sign_in(&credential)? {
                    Some((owner, expires_at)) => {
                        json!({ "owner": owner, "expiresAt": js::number(expires_at) })
                    }
                    None => Value::Null,
                }
            }
            "cancelPairing" => {
                let id = need(a, "id")?;
                Value::Bool(self.registry()?.cancel_pairing(&id))
            }
            "failureSources" => json!(self.registry()?.failure_sources()?),
            "exchange" => {
                let input = a.get("input").cloned().unwrap_or(Value::Null);
                self.registry()?
                    .exchange(&Exchange {
                        code: need(&input, "code")?,
                        label: need(&input, "label")?,
                        source: need(&input, "source")?,
                        fallback_label: text(&input, "fallbackLabel"),
                        attempt_id: text(&input, "attemptId"),
                        browser: input.get("browser") == Some(&Value::Bool(true)),
                    })?
                    .to_value()
            }
            "membersToVouch" => {
                let max = number(a, "max").unwrap_or(0.0) as usize;
                json!(self.registry()?.members_to_vouch(max)?)
            }
            "vouchMember" => {
                let (email, role) = (need(a, "email")?, role(a, "role"));
                let role = role.ok_or_else(|| Thrown::Scenario("a role".to_owned()))?;
                self.registry()?.vouch_member(&email, role)?;
                Value::Null
            }
            "issue" => {
                let input = a.get("input").cloned().unwrap_or(Value::Null);
                let issued = self.registry()?.issue(Issue {
                    label: need(&input, "label")?,
                    scopes: input
                        .get("scopes")
                        .and_then(Value::as_array)
                        .map(|scopes| scopes_of(scopes))
                        .unwrap_or_default(),
                    user_id: text(&input, "userId"),
                    email: text(&input, "email"),
                })?;
                issued_value(&issued.token, &issued.session)
            }
            "issueMoveIn" => {
                let input = a.get("input").cloned().unwrap_or(Value::Null);
                let role = role(&input, "teamRole")
                    .ok_or_else(|| Thrown::Scenario("a role".to_owned()))?;
                let (label, email, bot) = (
                    need(&input, "label")?,
                    need(&input, "email")?,
                    need(&input, "bot")?,
                );
                let issued = self.registry()?.issue_move_in(&label, &email, role, &bot)?;
                issued_value(&issued.token, &issued.session)
            }
            "revokeMoveIns" => {
                let bot = need(a, "bot")?;
                json!(self.registry()?.revoke_move_ins(&bot)?)
            }
            "issuePortal" => {
                let input = a.get("input").cloned().unwrap_or(Value::Null);
                let (email, grant) = (need(&input, "email")?, need(&input, "grant")?);
                let scopes = input
                    .get("scopes")
                    .and_then(Value::as_array)
                    .map(|scopes| scopes_of(scopes))
                    .unwrap_or_default();
                let issued = self.registry()?.issue_portal(&email, &grant, scopes)?;
                issued_value(&issued.token, &issued.session)
            }
            "attemptAllowed" => {
                let source = need(a, "source")?;
                match self.registry()?.attempt_allowed(&source) {
                    Attempt::Allowed => json!({ "ok": true }),
                    Attempt::Locked { retry_after_ms } => {
                        json!({ "ok": false, "retryAfterMs": js::number(retry_after_ms) })
                    }
                }
            }
            "noteFailure" => {
                let source = need(a, "source")?;
                self.registry()?.note_failure(&source);
                Value::Null
            }
            "clearFailures" => {
                let source = need(a, "source")?;
                self.registry()?.clear_failures(&source);
                Value::Null
            }
            "membershipChanged" => {
                self.registry()?.membership_changed();
                Value::Null
            }
            "recheckMembership" => {
                self.registry()?.recheck_membership()?;
                Value::Null
            }
            "revalidateEmailSessions" => {
                self.registry()?.revalidate_email_sessions()?;
                Value::Null
            }
            "authenticate" => {
                let token = text(a, "token");
                record_value(self.registry()?.authenticate(token.as_deref())?)
            }
            "renew" => {
                let id = need(a, "id")?;
                Value::Bool(self.registry()?.renew(&id)?)
            }
            "isLive" => {
                let id = need(a, "id")?;
                Value::Bool(self.registry()?.is_live(&id)?)
            }
            "record" => {
                let id = need(a, "id")?;
                record_value(self.registry()?.record(&id)?)
            }
            "list" => {
                let persons = a.get("persons").cloned();
                let name = |record: &SessionRecord| {
                    persons
                        .as_ref()
                        .and_then(|persons| persons.get(&record.label))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned()
                };
                let sessions = match persons {
                    Some(_) => self.registry()?.list(Some(&name))?,
                    None => self.registry()?.list(None)?,
                };
                sessions_value(&sessions)
            }
            "bearerDigests" => {
                let ids: Vec<String> = a
                    .get("ids")
                    .and_then(Value::as_array)
                    .map(|ids| {
                        ids.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                Value::Array(
                    self.registry()?
                        .bearer_digests(&ids)?
                        .into_iter()
                        .map(|(id, token_hash)| json!({ "id": id, "tokenHash": token_hash }))
                        .collect(),
                )
            }
            "pairingDigests" => {
                let max = number(a, "max").unwrap_or(0.0) as usize;
                json!(self.registry()?.pairing_digests(max)?)
            }
            "memberPhones" => sessions_value(&self.registry()?.member_phones()?),
            "closeMemberPhones" => json!(self.registry()?.close_member_phones()?),
            "leftTeam" => {
                let token = need(a, "token")?;
                Value::Bool(self.registry()?.left_team(&token))
            }
            "closeMemberBrowsers" => json!(self.registry()?.close_member_browsers()?),
            "revokeMember" => {
                let (email, keep) = (need(a, "email")?, role(a, "keepRole"));
                json!(self.registry()?.revoke_member(&email, keep)?)
            }
            "revoke" => {
                let id = need(a, "id")?;
                Value::Bool(self.registry()?.revoke(&id)?)
            }
            "issueStreamTicket" => {
                let id = need(a, "id")?;
                let ticket = self.registry()?.issue_stream_ticket(&id)?;
                json!({ "ticket": ticket.ticket, "expiresAt": js::number(ticket.expires_at) })
            }
            "ticketOwner" => {
                let ticket = need(a, "ticket")?;
                json!(self.registry()?.ticket_owner(&ticket))
            }
            "redeemStreamTicket" => {
                let ticket = need(a, "ticket")?;
                record_value(self.registry()?.redeem_stream_ticket(&ticket)?)
            }
            "requireAdmin" => {
                let refusal = a.get("refusal").cloned().unwrap_or(Value::Null);
                self.registry()?.require_admin(UserError {
                    error: need(&refusal, "error")?,
                    error_key: need(&refusal, "errorKey")?,
                    error_params: refusal
                        .get("errorParams")
                        .and_then(Value::as_object)
                        .cloned(),
                });
                Value::Null
            }
            "close" => {
                self.registry()?.close()?;
                Value::Null
            }
            "daysMs" => js::number(auth_rs::days_ms(
                text(a, "value").as_deref(),
                number(a, "fallback").unwrap_or(0.0),
            )),
            "pairingRequest" => {
                match auth_rs::pairing_request(a.get("body").unwrap_or(&Value::Null), self.policy) {
                    Ok(request) => request.to_value(),
                    Err(error) => json!({ "error": error }),
                }
            }
            "cookieMaxAgeSeconds" => js::number(auth_rs::cookie_max_age_seconds(
                number(a, "expiresAt").unwrap_or(0.0),
                number(a, "now").unwrap_or(0.0),
            )),
            "isPairingCredential" => {
                Value::Bool(auth_rs::is_pairing_credential(&need(a, "value")?))
            }
            "generate" => {
                let mut entropy = auth_rs::system_entropy();
                let code = auth_rs::generate_pairing_code(&mut entropy).unwrap_or_default();
                let credential =
                    auth_rs::generate_pairing_credential(&mut entropy).unwrap_or_default();
                json!({ "code": is_code(&code), "credential": is_base64url(&credential, "omb_pair_", 43) })
            }
            "seatCount" => {
                let list = |key: &str| -> Vec<String> {
                    a.get(key)
                        .and_then(Value::as_array)
                        .map(|entries| {
                            entries
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let sessions = match a.get("sessions") {
                    Some(Value::Array(sessions)) => sessions.iter().map(session_view).collect(),
                    _ => self.registry()?.list(None)?,
                };
                json!(auth_rs::seat_count(
                    &list("admins"),
                    &list("members"),
                    &sessions
                ))
            }
            other => return Err(Thrown::Scenario(format!("no step {other}"))),
        })
    }
}

fn fail(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(2);
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [scenario_path, phase, dir] = arguments.as_slice() else {
        fail("usage: sessions <scenario.json> <phase> <dir>");
    };
    let read = |path: &str| -> Value {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| fail(&format!("{path} could not be read")))
    };
    let scenario = read(scenario_path);
    let phase: usize = phase
        .parse()
        .unwrap_or_else(|_| fail("the phase is a number"));
    let state_path = format!("{dir}/state.json");
    let state = if phase == 0 {
        let options = scenario.get("options").cloned().unwrap_or(Value::Null);
        json!({
            "now": scenario.get("start").cloned().unwrap_or(Value::Null),
            "vars": {},
            "aliases": [],
            "counts": {},
            "membership": options.get("membership").cloned().unwrap_or(Value::Null),
            "snapshot": options.get("snapshot").cloned().unwrap_or_else(|| Value::from("none")),
        })
    } else {
        read(&state_path)
    };
    let env = scenario.get("env").cloned().unwrap_or(Value::Null);
    let mut harness = Harness {
        dir: dir.clone(),
        shared: Arc::new(Mutex::new(Shared {
            now: number(&state, "now").unwrap_or(0.0),
            membership: state.get("membership").cloned().unwrap_or(Value::Null),
            snapshot: text(&state, "snapshot").unwrap_or_else(|| "none".to_owned()),
            issued: Vec::new(),
            revoked: Vec::new(),
            logs: Vec::new(),
        })),
        vars: state
            .get("vars")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        aliases: state
            .get("aliases")
            .and_then(Value::as_array)
            .map(|aliases| {
                aliases
                    .iter()
                    .filter_map(|pair| {
                        Some((
                            pair.get(0)?.as_str()?.to_owned(),
                            pair.get(1)?.as_str()?.to_owned(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        counts: state
            .get("counts")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        registry: None,
        policy: Policy::from_env(
            text(&env, "ttlDays").as_deref(),
            text(&env, "maxDays").as_deref(),
        ),
        scenario,
    };
    let steps = harness
        .scenario
        .get("phases")
        .and_then(|phases| phases.get(phase))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_else(|| fail("the scenario has no such phase"));
    for step in &steps {
        let op = text(step, "op").unwrap_or_else(|| fail("a step has no op"));
        let outcome = harness
            .fill(step)
            .and_then(|filled| harness.step(&op, &filled));
        let mut line = Map::new();
        line.insert("op".to_owned(), Value::from(op.clone()));
        match outcome {
            Ok(out) => {
                if let Some(name) = text(step, "save") {
                    harness.vars.insert(name, out.clone());
                }
                harness.remember(&op, &out);
                line.insert("out".to_owned(), out);
            }
            Err(Thrown::Refused(thrown)) => {
                line.insert("throws".to_owned(), thrown);
            }
            Err(Thrown::Scenario(fault)) => fail(&format!("step {op}: {fault}")),
        }
        {
            let mut state = lock(&harness.shared);
            for (key, seen) in [
                ("issued", std::mem::take(&mut state.issued)),
                ("revoked", std::mem::take(&mut state.revoked)),
                ("logs", std::mem::take(&mut state.logs)),
            ] {
                if !seen.is_empty() {
                    line.insert(key.to_owned(), Value::Array(seen));
                }
            }
        }
        let mut text = js::stringify(&Value::Object(line));
        for (raw, alias) in &harness.aliases {
            text = text.replace(raw, alias);
        }
        println!("{text}");
    }
    let state = {
        let shared = lock(&harness.shared);
        json!({
            "now": js::number(shared.now),
            "vars": harness.vars,
            "aliases": harness.aliases.iter().map(|(raw, alias)| json!([raw, alias])).collect::<Vec<Value>>(),
            "counts": harness.counts,
            "membership": shared.membership,
            "snapshot": shared.snapshot,
        })
    };
    if std::fs::write(&state_path, js::stringify(&state)).is_err() {
        fail("the state could not be saved");
    }
}
