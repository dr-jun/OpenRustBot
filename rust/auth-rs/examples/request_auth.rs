//! Request authentication driven by a scenario, one JSON line per step: what
//! `scripts/request-auth-diff.sh` runs beside the original (`scripts/request-auth-original.mjs`,
//! the same steps, the same lines). A test tool, not part of the app.
//!
//!   request_auth <scenario.json> <phase> <dir>

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use auth_rs::{
    AuthVia, BOT_PROFILE_PATCH_FIELDS, BROWSER_SIGN_IN, BotAccessLevel, CLIENT_ALLOW, Exchange,
    Features, HeaderValue, Issue, LoopbackTrust, LoopbackTrustInput, NodeHeaders, OpenPairing,
    Options, PROXY_HEADERS, PeerSocket, Policy, PublicSession, Request, RequestAuth,
    ResolveOptions, SERVICE_ALLOW, Scope, SessionCookieOptions, SessionError, SessionRecord,
    SessionRegistry, SignInAllowList, TEAM_LEFT_REFUSAL, TeamMember, TeamRole, Unreadable,
    UserError, accept_legacy_origins, admin_only_bot_setting, allow_list_from_config,
    allowed_scopes, bearer_token, bot_profile_settings, clear_session_cookie,
    client_bot_patch_violation, client_group_patch_violation, companion_deny_reason,
    email_scopes_snapshot, fold_node_headers, from_browser, from_own_page, ipc_peer,
    is_allowed_origin, is_companion_notice, is_loopback_host, is_proxied, is_same_origin, js,
    label_from_user_agent, member_bot_create_violation, member_bot_patch_violation, network_peer,
    owner_or_admin, parse_allow_list, parse_cookies, parse_request_url,
    parse_request_url_with_base, proves_same_origin, request_origin, request_source,
    required_scope, resolve_loopback_trust, resolve_request_auth, sanitize_source,
    serialize_session_cookie, service_allowed, session_cookie_name, sign_in_enabled,
};
use serde_json::{Map, Value, json};
use url::Url;

struct Shared {
    now: f64,
    membership: Value,
    sign_in_config: Value,
    recheck_ms: f64,
    logs: Vec<Value>,
}

fn lock(shared: &Arc<Mutex<Shared>>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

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

fn issued_value(token: &str, session: &PublicSession) -> Value {
    json!({ "token": token, "session": session.to_value() })
}

fn record_value(record: Option<SessionRecord>) -> Value {
    record.map_or(Value::Null, |record| record.to_value())
}

fn parse_header_value(value: &Value) -> Option<HeaderValue> {
    match value {
        Value::String(s) => Some(HeaderValue::One(s.clone())),
        Value::Array(items) => Some(HeaderValue::Many(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        )),
        _ => None,
    }
}

fn build_headers(req_val: &Value) -> NodeHeaders {
    if let Some(raw) = req_val.get("rawHeaders").and_then(Value::as_array) {
        let pairs: Vec<(&str, &str)> = raw
            .iter()
            .filter_map(|pair| {
                let arr = pair.as_array()?;
                Some((arr.first()?.as_str()?, arr.get(1)?.as_str()?))
            })
            .collect();
        return fold_node_headers(pairs);
    }
    let mut headers = NodeHeaders::new();
    if let Some(obj) = req_val.get("headers").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(hv) = parse_header_value(v) {
                headers.insert(k.clone(), hv);
            }
        }
    }
    headers
}

fn build_request(req_val: &Value) -> Request {
    let method = text(req_val, "method");
    let headers = build_headers(req_val);
    let socket = req_val.get("socket").and_then(|s| {
        s.as_object().map(|obj| PeerSocket {
            remote_address: obj
                .get("remoteAddress")
                .and_then(Value::as_str)
                .map(str::to_owned),
            remote_family: obj
                .get("remoteFamily")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    });
    Request {
        method,
        headers,
        socket,
    }
}

fn build_features(val: Option<&Value>) -> Features {
    Features {
        shared_computers: val
            .and_then(|v| v.get("sharedComputers"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

fn build_url(args: &Value) -> Result<Url, Thrown> {
    let target = args.get("target").and_then(Value::as_str);
    if let Some(base) = args.get("base").and_then(Value::as_str) {
        parse_request_url_with_base(target, base).map_err(|e| Thrown::Scenario(e.to_string()))
    } else {
        let port = number(args, "port").unwrap_or(8799.0) as u16;
        parse_request_url(target, port).map_err(|e| Thrown::Scenario(e.to_string()))
    }
}

fn url_search(url: &Url) -> String {
    match url.query() {
        Some(q) if !q.is_empty() => format!("?{q}"),
        _ => String::new(),
    }
}

fn strings_field(value: &Value, key: &str) -> Option<Vec<String>> {
    value.get(key).and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

fn allow_list_from_value(value: &Value) -> SignInAllowList {
    let admins = strings_field(value, "admins");
    let members = strings_field(value, "members");
    allow_list_from_config(admins.as_deref(), members.as_deref())
}

fn raw_allow_list(value: &Value) -> SignInAllowList {
    SignInAllowList {
        admins: strings_field(value, "admins").unwrap_or_default(),
        members: strings_field(value, "members").unwrap_or_default(),
    }
}

fn allow_list_to_value(list: &SignInAllowList) -> Value {
    json!({
        "admins": list.admins,
        "members": list.members,
    })
}

impl Harness {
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
                other => return Err(Thrown::Scenario(format!("no filter {other}"))),
            });
        }
        Ok(value)
    }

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
        let mut options = Options::new(self.file());
        options.policy = self.policy;
        let shared = self.shared.clone();
        options.now = Box::new(move || lock(&shared).now);
        let shared = self.shared.clone();
        options.log = Box::new(move |line| lock(&shared).logs.push(Value::from(line)));
        let (has_sign_in_config, listed, recheck_ms) = {
            let state = lock(&self.shared);
            (
                !state.sign_in_config.is_null(),
                !state.membership.is_null(),
                state.recheck_ms,
            )
        };
        options.recheck_ms = recheck_ms;
        if has_sign_in_config {
            let shared = self.shared.clone();
            options.email_scopes_snapshot = Some(email_scopes_snapshot(move || {
                Ok(allow_list_from_value(&lock(&shared).sign_in_config))
            }));
        } else if listed {
            let shared = self.shared.clone();
            options.email_scopes = Some(Arc::new(move |email: &str| {
                lookup(&lock(&shared).membership, email)
            }));
        }
        self.registry = Some(SessionRegistry::open(options)?);
        Ok(Value::Bool(true))
    }

    fn step(&mut self, op: &str, a: &Value) -> Step {
        Ok(match op {
            "open" => return self.open(),
            "close" => {
                self.registry()?.close()?;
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
                Value::Null
            }
            "signInConfig" => {
                {
                    let mut state = lock(&self.shared);
                    state.sign_in_config = a.get("signIn").cloned().unwrap_or_else(|| json!({}));
                }
                if a.get("notify") == Some(&Value::Bool(true))
                    && let Some(registry) = self.registry.as_mut()
                {
                    registry.membership_changed();
                }
                Value::Null
            }
            "parseAllowList" => Value::Array(
                parse_allow_list(text(a, "value").as_deref())
                    .into_iter()
                    .map(Value::from)
                    .collect(),
            ),
            "allowedScopes" => {
                let email = need(a, "email")?;
                let list = raw_allow_list(a.get("list").unwrap_or(&Value::Null));
                match allowed_scopes(&email, &list) {
                    Some(scopes) => Value::Array(
                        scopes
                            .into_iter()
                            .map(|scope| Value::from(scope.as_str()))
                            .collect(),
                    ),
                    None => Value::Null,
                }
            }
            "signInEnabled" => {
                let list = raw_allow_list(a.get("list").unwrap_or(&Value::Null));
                Value::Bool(sign_in_enabled(&list))
            }
            "allowListFromConfig" => allow_list_to_value(&allow_list_from_value(
                a.get("signIn").unwrap_or(&Value::Null),
            )),
            "file" => {
                let file = self.file();
                std::fs::read(&file).map_or(Value::Null, |bytes| {
                    Value::from(String::from_utf8_lossy(&bytes).into_owned())
                })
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
                let issued = self.registry()?.issue_move_in(
                    &need(&input, "label")?,
                    &need(&input, "email")?,
                    role,
                    &need(&input, "bot")?,
                )?;
                issued_value(&issued.token, &issued.session)
            }
            "issueStreamTicket" => {
                let id = need(a, "id")?;
                let ticket = self.registry()?.issue_stream_ticket(&id)?;
                json!({ "ticket": ticket.ticket, "expiresAt": js::number(ticket.expires_at) })
            }
            "ticketOwner" => json!(self.registry()?.ticket_owner(&need(a, "ticket")?)),
            "revoke" => Value::Bool(self.registry()?.revoke(&need(a, "id")?)?),
            "revokeMember" => {
                let (email, keep) = (need(a, "email")?, role(a, "keepRole"));
                json!(self.registry()?.revoke_member(&email, keep)?)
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
            "list" => Value::Array(
                self.registry()?
                    .list(None)?
                    .iter()
                    .map(PublicSession::to_value)
                    .collect(),
            ),
            "record" => record_value(self.registry()?.record(&need(a, "id")?)?),
            // ---- request-auth exports ----
            "constants" => json!({
                "browserSignIn": BROWSER_SIGN_IN,
                "proxyHeaders": PROXY_HEADERS,
                "teamLeftRefusal": TEAM_LEFT_REFUSAL,
                "botProfilePatchFields": BOT_PROFILE_PATCH_FIELDS,
                "serviceAllowCount": SERVICE_ALLOW.len(),
                "clientAllowCount": CLIENT_ALLOW.len(),
            }),
            "serviceAllowed" => {
                Value::Bool(service_allowed(&need(a, "method")?, &need(a, "path")?))
            }
            "requiredScope" => Value::from(
                required_scope(
                    &need(a, "method")?,
                    &need(a, "path")?,
                    build_features(a.get("features")),
                )
                .as_str(),
            ),
            "ownerOrAdmin" => {
                let auth_val = a.get("auth").unwrap_or(&Value::Null);
                let kind = need(auth_val, "kind")?;
                let scopes = auth_val
                    .get("scopes")
                    .and_then(Value::as_array)
                    .map(|s| scopes_of(s))
                    .unwrap_or_default();
                let auth = if kind == "loopback" {
                    RequestAuth::Loopback {
                        scopes,
                        trust: text(auth_val, "trust").and_then(|t| LoopbackTrust::parse(&t)),
                        companion_device: text(auth_val, "companionDevice"),
                    }
                } else {
                    let via = match text(auth_val, "via").as_deref() {
                        Some("cookie") => AuthVia::Cookie,
                        Some("ticket") => AuthVia::Ticket,
                        _ => AuthVia::Bearer,
                    };
                    let dir = format!("{}/dummy-owner", self.dir);
                    let _ = std::fs::remove_dir_all(&dir);
                    let path = format!("{dir}/sessions.json");
                    let mut opts = Options::new(path);
                    opts.now = Box::new(|| 1.0);
                    let mut reg = SessionRegistry::open(opts)?;
                    let issued = reg.issue(Issue {
                        label: "x".to_owned(),
                        scopes: scopes.clone(),
                        ..Default::default()
                    })?;
                    let record = reg
                        .authenticate(Some(&issued.token))?
                        .ok_or_else(|| Thrown::Scenario("dummy session missing".to_owned()))?;
                    reg.close()?;
                    let _ = std::fs::remove_dir_all(&dir);
                    RequestAuth::Session {
                        session: Box::new(record),
                        via,
                        scopes,
                    }
                };
                Value::Bool(owner_or_admin(&auth))
            }
            "resolveLoopbackTrust" => {
                let mut env = HashMap::new();
                if let Some(obj) = a.get("env").and_then(Value::as_object) {
                    for (k, v) in obj {
                        if let Some(s) = v.as_str() {
                            env.insert(k.clone(), s.to_owned());
                        }
                    }
                }
                let input = LoopbackTrustInput {
                    env,
                    desktop_managed: a.get("desktopManaged") == Some(&Value::Bool(true)),
                    hosted_workspace: a.get("hostedWorkspace") == Some(&Value::Bool(true)),
                    cloud_home: a.get("cloudHome") == Some(&Value::Bool(true)),
                    from_source: a.get("fromSource") == Some(&Value::Bool(true)),
                };
                resolve_loopback_trust(&input).to_value()
            }
            "isLoopbackHost" => Value::Bool(is_loopback_host(text(a, "host").as_deref())),
            "fromBrowser" => Value::Bool(from_browser(&build_request(
                a.get("req").unwrap_or(&Value::Null),
            ))),
            "isAllowedOrigin" => Value::Bool(is_allowed_origin(text(a, "origin").as_deref())),
            "requestOrigin" => {
                match request_origin(&build_request(a.get("req").unwrap_or(&Value::Null))) {
                    Some(origin) => Value::from(origin),
                    None => Value::Null,
                }
            }
            "isProxied" => Value::Bool(is_proxied(&build_request(
                a.get("req").unwrap_or(&Value::Null),
            ))),
            "networkPeer" => Value::Bool(network_peer(&build_request(
                a.get("req").unwrap_or(&Value::Null),
            ))),
            "ipcPeer" => Value::Bool(ipc_peer(&build_request(
                a.get("req").unwrap_or(&Value::Null),
            ))),
            "acceptLegacyOrigins" => {
                let origins: Vec<String> = a
                    .get("origins")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                accept_legacy_origins(origins);
                Value::Null
            }
            "isSameOrigin" => Value::Bool(is_same_origin(&build_request(
                a.get("req").unwrap_or(&Value::Null),
            ))),
            "fromOwnPage" => Value::Bool(from_own_page(&build_request(
                a.get("req").unwrap_or(&Value::Null),
            ))),
            "provesSameOrigin" => Value::Bool(proves_same_origin(&build_request(
                a.get("req").unwrap_or(&Value::Null),
            ))),
            "requestSource" => Value::from(request_source(&build_request(
                a.get("req").unwrap_or(&Value::Null),
            ))),
            "sanitizeSource" => Value::from(sanitize_source(&need(a, "value")?)),
            "labelFromUserAgent" => {
                Value::from(label_from_user_agent(text(a, "userAgent").as_deref()))
            }
            "parseCookies" => {
                let map = parse_cookies(text(a, "header").as_deref());
                Value::Array(map.into_iter().map(|(k, v)| json!([k, v])).collect())
            }
            "bearerToken" => {
                let hv = a.get("header").and_then(parse_header_value);
                match bearer_token(hv.as_ref()) {
                    Some(token) => Value::from(token),
                    None => Value::Null,
                }
            }
            "sessionCookieName" => {
                let port = number(a, "port").unwrap_or(0.0) as u16;
                Value::from(session_cookie_name(port, &need(a, "environmentId")?))
            }
            "serializeSessionCookie" => Value::from(serialize_session_cookie(
                &need(a, "name")?,
                &need(a, "token")?,
                SessionCookieOptions {
                    secure: a.get("secure") == Some(&Value::Bool(true)),
                    max_age_seconds: number(a, "maxAgeSeconds").unwrap_or(0.0),
                },
            )),
            "clearSessionCookie" => Value::from(clear_session_cookie(&need(a, "name")?)),
            "clientBotPatchViolation" => match client_bot_patch_violation(
                a.get("body").unwrap_or(&Value::Null),
                a.get("ownMausBot") == Some(&Value::Bool(true)),
                a.get("teamMember") == Some(&Value::Bool(true)),
            ) {
                Some(k) => Value::from(k),
                None => Value::Null,
            },
            "adminOnlyBotSetting" => {
                let fields = a
                    .get("fields")
                    .and_then(Value::as_object)
                    .ok_or_else(|| Thrown::Scenario("fields must be an object".to_owned()))?;
                match admin_only_bot_setting(fields) {
                    Some(k) => Value::from(k),
                    None => Value::Null,
                }
            }
            "botProfileSettings" => {
                let fields = a
                    .get("fields")
                    .and_then(Value::as_object)
                    .ok_or_else(|| Thrown::Scenario("fields must be an object".to_owned()))?;
                Value::Object(bot_profile_settings(fields))
            }
            "memberBotPatchViolation" => {
                let level = BotAccessLevel::parse(&need(a, "level")?)
                    .ok_or_else(|| Thrown::Scenario("invalid level".to_owned()))?;
                match member_bot_patch_violation(
                    a.get("body").unwrap_or(&Value::Null),
                    level,
                    a.get("ownMausBot") == Some(&Value::Bool(true)),
                    a.get("teamMember") == Some(&Value::Bool(true)),
                ) {
                    Some(k) => Value::from(k),
                    None => Value::Null,
                }
            }
            "memberBotCreateViolation" => {
                let body = a
                    .get("body")
                    .and_then(Value::as_object)
                    .ok_or_else(|| Thrown::Scenario("body must be an object".to_owned()))?;
                match member_bot_create_violation(body) {
                    Some(k) => Value::from(k),
                    None => Value::Null,
                }
            }
            "clientGroupPatchViolation" => {
                match client_group_patch_violation(a.get("body").unwrap_or(&Value::Null)) {
                    Some(k) => Value::from(k),
                    None => Value::Null,
                }
            }
            "companionDenyReason" => match companion_deny_reason(
                &need(a, "method")?,
                &need(a, "path")?,
                a.get("authenticated") == Some(&Value::Bool(true)),
            ) {
                Some(denial) => denial.to_value(),
                None => Value::Null,
            },
            "isCompanionNotice" => {
                Value::Bool(is_companion_notice(&need(a, "method")?, &need(a, "path")?))
            }
            "foldHeaders" => {
                let raw = a
                    .get("raw")
                    .and_then(Value::as_array)
                    .ok_or_else(|| Thrown::Scenario("raw must be an array".to_owned()))?;
                let pairs: Vec<(&str, &str)> = raw
                    .iter()
                    .filter_map(|pair| {
                        let arr = pair.as_array()?;
                        Some((arr.first()?.as_str()?, arr.get(1)?.as_str()?))
                    })
                    .collect();
                fold_node_headers(pairs).to_value()
            }
            "parseUrl" => {
                let target = a.get("target").and_then(Value::as_str);
                let parsed = if let Some(base) = a.get("base").and_then(Value::as_str) {
                    parse_request_url_with_base(target, base)
                } else {
                    let port = number(a, "port").unwrap_or(8799.0) as u16;
                    parse_request_url(target, port)
                };
                match parsed {
                    Ok(url) => {
                        let ticket = url
                            .query_pairs()
                            .find(|(k, _)| k == "ticket")
                            .map(|(_, v)| v.into_owned());
                        json!({
                            "ok": true,
                            "pathname": url.path(),
                            "search": url_search(&url),
                            "ticket": ticket,
                        })
                    }
                    Err(_) => json!({ "ok": false }),
                }
            }
            "resolveRequestAuth" => {
                let req = build_request(a.get("req").unwrap_or(&Value::Null));
                let url = build_url(a.get("url").unwrap_or(&Value::Null))?;
                let cookie_name =
                    text(a, "cookieName").unwrap_or_else(|| "omb_session_8799_env".to_owned());
                let stream_path = text(a, "streamPath").unwrap_or_else(|| "/api/events".to_owned());
                let loopback_mutation_token = text(a, "loopbackMutationToken");
                let companion_mutation_token = text(a, "companionMutationToken");
                let cli_owner_token = text(a, "cliOwnerToken");
                let features = build_features(a.get("features"));
                let loopback_trust =
                    text(a, "loopbackTrust").and_then(|t| LoopbackTrust::parse(&t));
                let trust_local_browser = a.get("trustLocalBrowser") == Some(&Value::Bool(true));

                let restricted_mode = text(a, "restrictedMode");
                let restricted_fn = |session: &SessionRecord,
                                     method: &str,
                                     path: &str,
                                     u: &Url|
                 -> Option<String> {
                    match restricted_mode.as_deref() {
                        Some("empty") => Some(String::new()),
                        Some("null") | None => None,
                        Some("echo") => Some(format!(
                            "restricted:{}:{}:{}:{}",
                            session.id,
                            method,
                            path,
                            url_search(u)
                        )),
                        Some("moveIn") => session.move_in.as_deref().and_then(|bot| {
                            if path == format!("/api/bots/{bot}/move-in") {
                                None
                            } else {
                                Some(format!("forbidden: move-in session limited to {bot}"))
                            }
                        }),
                        Some(other) => other.strip_prefix("deny:").map(str::to_owned),
                    }
                };
                let scope_refusal_mode = text(a, "scopeRefusalMode");
                let scope_refusal_fn = |method: &str, path: &str| -> Option<String> {
                    match scope_refusal_mode.as_deref() {
                        Some("empty") => Some(String::new()),
                        Some("null") | None => None,
                        Some("echo") => Some(format!("scope-denied:{method}:{path}")),
                        Some(other) => other.strip_prefix("custom:").map(str::to_owned),
                    }
                };

                let has_restricted = restricted_mode.is_some();
                let has_scope_refusal = scope_refusal_mode.is_some();
                let registry = self.registry()?;
                let mut opts = ResolveOptions {
                    sessions: registry,
                    cookie_name: &cookie_name,
                    stream_path: &stream_path,
                    url: &url,
                    loopback_mutation_token: loopback_mutation_token.as_deref(),
                    companion_mutation_token: companion_mutation_token.as_deref(),
                    features,
                    loopback_trust,
                    cli_owner_token: cli_owner_token.as_deref(),
                    trust_local_browser,
                    restricted: has_restricted.then_some(&restricted_fn as _),
                    scope_refusal: has_scope_refusal.then_some(&scope_refusal_fn as _),
                };
                resolve_request_auth(&req, &mut opts)?.to_value()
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
        fail("usage: request_auth <scenario.json> <phase> <dir>");
    };
    let read = |path: &str| -> Value {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| fail(&format!("could not read {path}")))
    };
    let scenario = read(scenario_path);
    let phase: usize = phase
        .parse()
        .unwrap_or_else(|_| fail("phase must be a number"));
    let state_path = format!("{dir}/state.json");
    let state = if phase == 0 {
        json!({
            "now": scenario.get("start").and_then(Value::as_f64).unwrap_or(0.0),
            "vars": {},
            "aliases": [],
            "counts": {},
            "membership": scenario.get("options").and_then(|o| o.get("membership")).cloned().unwrap_or(Value::Null),
            "signInConfig": scenario.get("options").and_then(|o| o.get("signInConfig")).cloned().unwrap_or(Value::Null),
            "recheckMs": scenario.get("options").and_then(|o| o.get("recheckMs")).and_then(Value::as_f64).unwrap_or(0.0),
        })
    } else {
        read(&state_path)
    };
    let env = scenario.get("env").cloned().unwrap_or(Value::Null);
    let policy = Policy::from_env(
        text(&env, "ttlDays").as_deref(),
        text(&env, "maxDays").as_deref(),
    );
    let shared = Arc::new(Mutex::new(Shared {
        now: number(&state, "now").unwrap_or(0.0),
        membership: state.get("membership").cloned().unwrap_or(Value::Null),
        sign_in_config: state.get("signInConfig").cloned().unwrap_or(Value::Null),
        recheck_ms: number(&state, "recheckMs").unwrap_or(0.0),
        logs: Vec::new(),
    }));
    let aliases = state
        .get("aliases")
        .and_then(Value::as_array)
        .map(|pairs| {
            pairs
                .iter()
                .filter_map(|pair| {
                    let pair = pair.as_array()?;
                    Some((
                        pair.first()?.as_str()?.to_owned(),
                        pair.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut harness = Harness {
        dir: dir.clone(),
        shared,
        vars: state
            .get("vars")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        aliases,
        counts: state
            .get("counts")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        registry: None,
        policy,
    };
    let Some(steps) = scenario
        .get("phases")
        .and_then(Value::as_array)
        .and_then(|phases| phases.get(phase))
        .and_then(Value::as_array)
    else {
        fail("the scenario has no such phase");
    };
    for step in steps {
        let Some(op) = text(step, "op") else {
            fail("a step needs `op`");
        };
        let mut line = Map::new();
        line.insert("op".to_owned(), Value::from(op.clone()));
        match harness.fill(step).and_then(|args| harness.step(&op, &args)) {
            Ok(out) => {
                if let Some(save) = text(step, "save") {
                    harness.vars.insert(save, out.clone());
                }
                harness.remember(&op, &out);
                line.insert("out".to_owned(), out);
            }
            Err(Thrown::Refused(error)) => {
                line.insert("throws".to_owned(), error);
            }
            Err(Thrown::Scenario(message)) => fail(&message),
        }
        let logs = {
            let mut state = lock(&harness.shared);
            std::mem::take(&mut state.logs)
        };
        if !logs.is_empty() {
            line.insert("logs".to_owned(), Value::Array(logs));
        }
        let mut text = js::stringify(&Value::Object(line));
        for (raw, name) in &harness.aliases {
            text = text.replace(raw, name);
        }
        println!("{text}");
    }
    let next_state = {
        let state = lock(&harness.shared);
        json!({
            "now": js::number(state.now),
            "vars": harness.vars,
            "aliases": harness.aliases.iter().map(|(raw, name)| json!([raw, name])).collect::<Vec<Value>>(),
            "counts": harness.counts,
            "membership": state.membership,
            "signInConfig": state.sign_in_config,
            "recheckMs": js::number(state.recheck_ms),
        })
    };
    if let Err(error) = std::fs::write(&state_path, js::stringify(&next_state)) {
        fail(&error.to_string());
    }
}
