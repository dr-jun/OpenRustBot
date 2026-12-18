//! The custom MCP server entries of `config.json` as `server/mcp-registry.ts` and `shared/mcp-name.ts`
//! read, check, list and import them (F23, K150).
//!
//! Every check is written out as zod 4.6.7 makes it, so a refused entry is refused with the first issue
//! zod would list ([`crate::zod`] holds the words): an object's keys in the schema's order, then the keys a
//! strict object does not know; a record's keys in JavaScript's order, `__proto__` skipped; a list's items
//! before its length. Values are [`Js`] so key order and repeated keys are JavaScript's.

use crate::js::trim;
use crate::memory_upkeep::json::Js;
use crate::zod;

/// How many MCP servers one bot can use: the shared ones plus its own.
pub const MAX_MCP_SERVERS: usize = 20;
/// How many the whole install can hold.
pub const MAX_MCP_SERVERS_TOTAL: usize = 100;
const MAX_ARGS: usize = 64;
const MAX_ENV: usize = 64;
const MAX_HEADERS: usize = 32;
const MAX_RESULT_BUDGET: f64 = 2_000_000.0;
const CLIENT_SECRET_MAX: usize = 4_096;

/// `RESERVED_MCP_NAMES`.
const RESERVED_MCP_NAMES: &[&str] = &[
    "ogb",
    "computer",
    "agents",
    "composio",
    "data",
    "browser",
    "email",
    "device",
    "phone",
    "dweb",
    "openmausbot_connectors",
    "openmausbot_phone",
];

/// The names `Object.prototype` gives every plain object: `saved[key]` finds one of them on an object
/// that does not hold it.
pub const INHERITED_NAMES: &[&str] = &[
    "constructor",
    "__defineGetter__",
    "__defineSetter__",
    "hasOwnProperty",
    "__lookupGetter__",
    "__lookupSetter__",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toString",
    "valueOf",
    "__proto__",
    "toLocaleString",
];

const NAME_ERROR: &str =
    "Use 1–32 lowercase letters, numbers, underscores, or hyphens, starting with a letter.";
const WHOLE_BUDGET: &str = "The result size limit must be a whole number of characters.";
const CLIENT_ID_MISSING: &str =
    "Enter the client ID of the app registered with this server's sign-in provider.";
const CLIENT_ID_TEXT: &str = "A client ID is printable text on one line.";
const CLIENT_SECRET_TEXT: &str = "A client secret is printable text on one line.";
const SCOPE_WORDS: &str = "Scopes are single words, like offline_access or api://my-app/mcp.read.";
const NO_CLIENT_SECRET: &str = "No client secret is saved for this client ID. Enter it again, or leave it out for an app without one.";

/// `mcpServerNotFound(name)`.
pub fn not_found(name: &str) -> String {
    format!("MCP server \"{name}\" not found. It may have been removed: check Apps → MCP servers.")
}

/// Where a server runs when it is another computer's (`McpRunsOn`).
#[derive(Debug, Clone, PartialEq)]
pub struct RunsOn {
    pub environment_id: String,
    pub label: String,
}

/// An app pre-registered with the server's sign-in provider (`McpOAuthClientConfig`).
#[derive(Debug, Clone, PartialEq)]
pub struct OAuthClient {
    pub client_id: String,
    pub client_secret: Option<String>,
    /// Kept only when there is one: an empty list is left out.
    pub scopes: Vec<String>,
}

/// How a server is reached.
#[derive(Debug, Clone, PartialEq)]
pub enum Transport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Remote {
        /// `http` or `sse`.
        kind: String,
        url: String,
        headers: Vec<(String, String)>,
        oauth: Option<OAuthClient>,
    },
}

/// One stored entry as `parseStoredMcpServer` gives it (`StoredMcpServer`).
#[derive(Debug, Clone, PartialEq)]
pub struct Server {
    pub transport: Transport,
    pub enabled: bool,
    pub result_budget: Option<f64>,
    pub runs_on: Option<RunsOn>,
    /// `apps: false`.
    pub apps_off: bool,
    pub bot: Option<String>,
}

/// Why an entry is refused: the words the original answers with, or something this port does not do.
#[derive(Debug, Clone, PartialEq)]
pub enum Refused {
    Says(String),
    NotPorted(String),
}

impl From<String> for Refused {
    fn from(said: String) -> Self {
        Refused::Says(said)
    }
}

impl From<&str> for Refused {
    fn from(said: &str) -> Self {
        Refused::Says(said.to_owned())
    }
}

impl Server {
    pub fn remote(&self) -> bool {
        matches!(self.transport, Transport::Remote { .. })
    }

    pub fn url(&self) -> Option<&str> {
        match &self.transport {
            Transport::Remote { url, .. } => Some(url),
            Transport::Stdio { .. } => None,
        }
    }

    /// The entry as the original stores it, in the order its object literal writes the keys.
    pub fn to_js(&self) -> Js {
        let mut out: Vec<(String, Js)> = Vec::new();
        match &self.transport {
            Transport::Stdio { command, args, env } => {
                out.push(("command".into(), Js::string(command)));
                out.push((
                    "args".into(),
                    Js::Arr(args.iter().map(|arg| Js::string(arg)).collect()),
                ));
                out.push(("env".into(), pairs(env)));
            }
            Transport::Remote {
                kind,
                url,
                headers,
                oauth,
            } => {
                out.push(("type".into(), Js::string(kind)));
                out.push(("url".into(), Js::string(url)));
                out.push(("headers".into(), pairs(headers)));
                if let Some(oauth) = oauth {
                    let mut client = vec![("clientId".to_owned(), Js::string(&oauth.client_id))];
                    if let Some(secret) = &oauth.client_secret {
                        client.push(("clientSecret".into(), Js::string(secret)));
                    }
                    if !oauth.scopes.is_empty() {
                        client.push((
                            "scopes".into(),
                            Js::Arr(oauth.scopes.iter().map(|scope| Js::string(scope)).collect()),
                        ));
                    }
                    out.push(("oauth".into(), Js::Obj(client)));
                }
            }
        }
        out.push(("enabled".into(), Js::Bool(self.enabled)));
        if let Some(budget) = self.result_budget {
            out.push(("resultBudget".into(), Js::Num(budget)));
        }
        if let Some(runs_on) = &self.runs_on {
            out.push(("runsOn".into(), runs_on_js(runs_on)));
        }
        if self.apps_off {
            out.push(("apps".into(), Js::Bool(false)));
        }
        if let Some(bot) = &self.bot {
            out.push(("bot".into(), Js::string(bot)));
        }
        Js::Obj(out)
    }

    /// What the settings list shows of it (`listMcpServers`): names of secrets, never their values.
    pub fn listing(&self, name: &str) -> Vec<(String, Js)> {
        let mut out = vec![("name".to_owned(), Js::string(name))];
        let budget = self
            .result_budget
            .map(|budget| ("resultBudget".to_owned(), Js::Num(budget)));
        let runs_on = self
            .runs_on
            .as_ref()
            .map(|runs_on| ("runsOn".to_owned(), runs_on_js(runs_on)));
        let bot = self
            .bot
            .as_ref()
            .map(|bot| ("bot".to_owned(), Js::string(bot)));
        match &self.transport {
            Transport::Remote {
                kind,
                url,
                headers,
                oauth,
            } => {
                out.push(("type".into(), Js::string(kind)));
                out.push(("url".into(), Js::string(url)));
                out.push(("headerKeys".into(), sorted_keys(headers)));
                out.push(("enabled".into(), Js::Bool(self.enabled)));
                out.extend(budget);
                out.push(("apps".into(), Js::Bool(!self.apps_off)));
                if let Some(oauth) = oauth {
                    out.push((
                        "oauth".into(),
                        Js::Obj(vec![
                            ("clientId".into(), Js::string(&oauth.client_id)),
                            (
                                "scopes".into(),
                                Js::Arr(
                                    oauth.scopes.iter().map(|scope| Js::string(scope)).collect(),
                                ),
                            ),
                            (
                                "clientSecretConfigured".into(),
                                Js::Bool(oauth.client_secret.is_some()),
                            ),
                        ]),
                    ));
                }
                out.extend(runs_on);
                out.extend(bot);
            }
            Transport::Stdio { command, args, env } => {
                out.push(("command".into(), Js::string(command)));
                out.push((
                    "args".into(),
                    Js::Arr(args.iter().map(|arg| Js::string(arg)).collect()),
                ));
                out.push(("envKeys".into(), sorted_keys(env)));
                out.push(("enabled".into(), Js::Bool(self.enabled)));
                out.extend(budget);
                out.extend(runs_on);
                out.push(("apps".into(), Js::Bool(!self.apps_off)));
                out.extend(bot);
            }
        }
        out
    }
}

fn runs_on_js(runs_on: &RunsOn) -> Js {
    Js::Obj(vec![
        ("environmentId".into(), Js::string(&runs_on.environment_id)),
        ("label".into(), Js::string(&runs_on.label)),
    ])
}

fn pairs(entries: &[(String, String)]) -> Js {
    Js::Obj(
        entries
            .iter()
            .map(|(key, value)| (key.clone(), Js::string(value)))
            .collect(),
    )
}

/// `Object.keys(map).sort()`: names that are ASCII here, so a byte order is the code unit order.
fn sorted_keys(entries: &[(String, String)]) -> Js {
    let mut keys: Vec<&str> = entries.iter().map(|(key, _)| key.as_str()).collect();
    keys.sort_unstable();
    Js::Arr(keys.into_iter().map(Js::string).collect())
}

/// `/^[a-z][a-z0-9_-]{0,31}$/`.
pub fn is_mcp_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// `mcpServerNameError(name)`.
pub fn name_error(name: &str) -> Option<&'static str> {
    if !is_mcp_name(name) {
        return Some(NAME_ERROR);
    }
    if RESERVED_MCP_NAMES.contains(&name) {
        return Some("That name is reserved by OpenMausBot.");
    }
    None
}

/// `slugMcpName(raw)`.
pub fn slug_name(raw: &str) -> String {
    let lowered = trim(raw).to_lowercase();
    let mut dashed = String::new();
    let mut in_run = false;
    for c in lowered.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
            dashed.push(c);
            in_run = false;
        } else if !in_run {
            dashed.push('-');
            in_run = true;
        }
    }
    let trimmed = dashed.trim_matches('-');
    let cut: String = trimmed.chars().take(32).collect();
    let slug = cut.trim_end_matches('-');
    if slug.as_bytes().first().is_some_and(u8::is_ascii_lowercase) {
        return slug.to_owned();
    }
    if slug.is_empty() {
        return String::new();
    }
    let prefixed: String = format!("mcp-{slug}").chars().take(32).collect();
    prefixed.trim_end_matches('-').to_owned()
}

/// `looksRemote(raw)`.
pub fn looks_remote(raw: &Js) -> bool {
    let Js::Obj(entries) = raw else {
        return false;
    };
    zod::own(entries, "url").is_some()
        || matches!(zod::own(entries, "type"), Some(Js::Str(kind)) if kind == "http" || kind == "sse")
}

type Check<T> = Result<T, Refused>;

fn says<T>(message: impl Into<String>) -> Check<T> {
    Err(Refused::Says(message.into()))
}

fn object(value: Option<&Js>) -> Check<&[(String, Js)]> {
    match value {
        Some(Js::Obj(entries)) => Ok(entries),
        other => says(zod::invalid_type("object", other)),
    }
}

fn strict(entries: &[(String, Js)], known: &[&str]) -> Check<()> {
    let unknown = zod::unknown_keys(entries, known);
    if unknown.is_empty() {
        Ok(())
    } else {
        says(zod::unrecognized_keys(&unknown))
    }
}

fn string(value: Option<&Js>) -> Check<&str> {
    match value {
        Some(Js::Str(text)) => Ok(text),
        other => says(zod::invalid_type("string", other)),
    }
}

fn boolean(value: Option<&Js>) -> Check<bool> {
    match value {
        Some(Js::Bool(flag)) => Ok(*flag),
        other => says(zod::invalid_type("boolean", other)),
    }
}

fn min_len(text: &str, min: usize, message: Option<&str>) -> Check<()> {
    if zod::code_points(text) < min {
        return says(
            message.map_or_else(|| zod::too_small("string", min as f64, true), str::to_owned),
        );
    }
    Ok(())
}

fn max_len(text: &str, max: usize) -> Check<()> {
    if zod::code_points(text) > max {
        return says(zod::too_big("string", max as f64, true));
    }
    Ok(())
}

/// Every byte of `text` one `allowed` takes (an ASCII class, so a byte is a code unit), at least one.
fn all_bytes(text: &str, allowed: impl Fn(u8) -> bool) -> bool {
    !text.is_empty() && text.bytes().all(allowed)
}

fn word_or_dash(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// `/^[\x20-\x7e]+$/`.
fn printable(text: &str) -> bool {
    all_bytes(text, |b| (0x20..=0x7e).contains(&b))
}

/// `/^[\x21\x23-\x5b\x5d-\x7e]+$/`.
fn scope_word(text: &str) -> bool {
    all_bytes(text, |b| {
        b == 0x21 || (0x23..=0x5b).contains(&b) || (0x5d..=0x7e).contains(&b)
    })
}

/// `resultBudgetSchema`.
fn result_budget(value: &Js) -> Check<f64> {
    let n = match value {
        Js::Num(n) if n.is_finite() => *n,
        _ => return says(WHOLE_BUDGET),
    };
    if n.fract() != 0.0 || n.abs() > zod::MAX_SAFE_INTEGER {
        return says(WHOLE_BUDGET);
    }
    if n < 0.0 {
        return says("The result size limit cannot be negative.");
    }
    if n > MAX_RESULT_BUDGET {
        return says(
            "The result size limit can be at most 2,000,000 characters; use 0 for no limit.",
        );
    }
    Ok(n)
}

/// A record value the schema takes: a string, or `true` (keep the saved one) where `keep` allows it.
#[derive(Debug, Clone, PartialEq)]
enum Secret {
    Text(String),
    Keep,
}

/// `z.record(z.string(), z.string().max(16_384))`, or with `z.literal(true)` in a union when `keep`.
fn secret_record(value: &Js, keep: bool) -> Check<Vec<(String, Secret)>> {
    let Js::Obj(entries) = value else {
        return says(zod::invalid_type("record", Some(value)));
    };
    let mut out = Vec::new();
    for key in zod::keys(entries) {
        if key == "__proto__" {
            continue;
        }
        let Some(item) = zod::own(entries, key) else {
            continue;
        };
        let secret = match item {
            Js::Str(text) => {
                // A string too long is the string option's one issue, which does not stop it: the union
                // answers with it.
                max_len(text, 16_384)?;
                Secret::Text(text.clone())
            }
            Js::Bool(true) if keep => Secret::Keep,
            other if keep => {
                let _ = other;
                return says("Invalid input");
            }
            other => return says(zod::invalid_type("string", Some(other))),
        };
        out.push((key.to_owned(), secret));
    }
    Ok(out)
}

/// `runsOnSchema` (`.nullable()` for an edit): `Some(None)` is `null`.
fn runs_on(value: &Js, nullable: bool) -> Check<Option<RunsOn>> {
    if nullable && matches!(value, Js::Null) {
        return Ok(None);
    }
    let entries = object(Some(value))?;
    let environment_id = string(zod::own(entries, "environmentId"))?;
    if !(1..=128).contains(&environment_id.len()) || !all_bytes(environment_id, word_or_dash) {
        return says(zod::no_match(r"/^[\w-]{1,128}$/u"));
    }
    let label = trim(string(zod::own(entries, "label"))?);
    min_len(label, 1, None)?;
    max_len(label, 120)?;
    strict(entries, &["environmentId", "label"])?;
    Ok(Some(RunsOn {
        environment_id: environment_id.to_owned(),
        label: label.to_owned(),
    }))
}

fn bot_id(value: &Js) -> Check<String> {
    let bot = string(Some(value))?;
    if !(1..=128).contains(&bot.len()) || !all_bytes(bot, word_or_dash) {
        return says(zod::no_match("/^[A-Za-z0-9_-]{1,128}$/u"));
    }
    Ok(bot.to_owned())
}

/// The fields both kinds of entry share, as the schema read them.
struct Common {
    enabled: Option<bool>,
    result_budget: Option<f64>,
    /// `None`: left out; `Some(None)`: `null`.
    runs_on: Option<Option<RunsOn>>,
    apps: Option<bool>,
    bot: Option<String>,
}

fn common(entries: &[(String, Js)], mutation: bool) -> Check<Common> {
    let enabled = zod::own(entries, "enabled")
        .map(|value| boolean(Some(value)))
        .transpose()?;
    let result_budget = zod::own(entries, "resultBudget")
        .map(result_budget)
        .transpose()?;
    let runs_on = zod::own(entries, "runsOn")
        .map(|value| runs_on(value, mutation))
        .transpose()?;
    let apps = zod::own(entries, "apps")
        .map(|value| boolean(Some(value)))
        .transpose()?;
    let bot = zod::own(entries, "bot").map(bot_id).transpose()?;
    Ok(Common {
        enabled,
        result_budget,
        runs_on,
        apps,
        bot,
    })
}

/// `resolveSecrets(incoming, saved)`.
fn resolve_secrets(
    incoming: Vec<(String, Secret)>,
    saved: Option<&[(String, String)]>,
) -> Check<Vec<(String, String)>> {
    let mut values = Vec::new();
    for (key, value) in incoming {
        match value {
            Secret::Text(text) => values.push((key, text)),
            Secret::Keep => {
                let kept = saved.and_then(|saved| {
                    saved
                        .iter()
                        .find(|(name, _)| *name == key)
                        .map(|(_, value)| value.clone())
                });
                match kept {
                    Some(kept) => values.push((key, kept)),
                    // `saved[key]` on a saved map that does not hold it finds what every object inherits.
                    None if saved.is_some() && INHERITED_NAMES.contains(&key.as_str()) => {
                        return Err(Refused::NotPorted(format!(
                            "keeping a saved value named {key}, which every JavaScript object inherits"
                        )));
                    }
                    None => return says(format!("No saved value exists for {key}.")),
                }
            }
        }
    }
    Ok(values)
}

/// `/^[A-Za-z_][A-Za-z0-9_]*$/`.
fn env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes
        .first()
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

/// `isReservedMcpEnvEntry(name, value)`.
fn reserved_env(name: &str, value: &str) -> bool {
    if name == "ELECTRON_RUN_AS_NODE" {
        return value != "1";
    }
    name.starts_with("OMB_") || name.starts_with("OGB_")
}

/// `environmentEntryError(name, value)`.
fn env_error(name: &str, value: &str) -> Option<String> {
    if !env_name(name) {
        return Some(format!("Environment variable “{name}” is not valid."));
    }
    if reserved_env(name, value) {
        return Some(if name == "ELECTRON_RUN_AS_NODE" {
            format!(
                "Environment variable “{name}” is reserved by OpenMausBot; a custom server may set it to “1” only."
            )
        } else {
            format!("Environment variable “{name}” is reserved by OpenMausBot.")
        });
    }
    None
}

/// `HEADER_NAME`: RFC 9110 token characters, 1 to 128.
fn header_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                        | b'-'
                )
        })
}

/// `headerError(name, value)`.
fn header_error(name: &str, value: &str) -> Option<String> {
    if !header_name(name) {
        return Some(format!("Header “{name}” is not a valid header name."));
    }
    if value.contains(['\r', '\n']) {
        return Some(format!("Header “{name}” must be a single line."));
    }
    None
}

/// `urlError(value)`: credentials belong in a header, not in the address the listing shows.
fn url_error(value: &str) -> Option<&'static str> {
    let Ok(parsed) = url::Url::parse(value) else {
        return Some("Use a full address, like https://example.com/mcp.");
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return Some("The address must start with http:// or https://.");
    }
    if !parsed.username().is_empty() || parsed.password().is_some_and(|p| !p.is_empty()) {
        return Some("Put credentials in a header, not in the address.");
    }
    None
}

/// The `oauth` block as the schema reads it, before a kept secret is looked up.
struct OAuthInput {
    client_id: String,
    secret: Option<Secret>,
    scopes: Vec<String>,
}

fn oauth_input(value: &Js, mutation: bool) -> Check<OAuthInput> {
    let entries = object(Some(value))?;
    let client_id = trim(string(zod::own(entries, "clientId"))?);
    min_len(client_id, 1, Some(CLIENT_ID_MISSING))?;
    max_len(client_id, 512)?;
    if !printable(client_id) {
        return says(CLIENT_ID_TEXT);
    }
    let secret = match zod::own(entries, "clientSecret") {
        None => None,
        Some(Js::Bool(true)) if mutation => Some(Secret::Keep),
        Some(Js::Str(text)) => {
            min_len(text, 1, None)?;
            max_len(text, CLIENT_SECRET_MAX)?;
            if !printable(text) {
                return says(CLIENT_SECRET_TEXT);
            }
            Some(Secret::Text(text.clone()))
        }
        Some(_) if mutation => return says("Invalid input"),
        Some(other) => return says(zod::invalid_type("string", Some(other))),
    };
    let mut scopes = Vec::new();
    if let Some(value) = zod::own(entries, "scopes") {
        let Js::Arr(items) = value else {
            return says(zod::invalid_type("array", Some(value)));
        };
        for item in items {
            let scope = string(Some(item))?;
            max_len(scope, 256)?;
            if !scope_word(scope) {
                return says(SCOPE_WORDS);
            }
            scopes.push(scope.to_owned());
        }
        if items.len() > 32 {
            return says(zod::too_big("array", 32.0, true));
        }
    }
    strict(entries, &["clientId", "clientSecret", "scopes"])?;
    Ok(OAuthInput {
        client_id: client_id.to_owned(),
        secret,
        scopes,
    })
}

/// `resolveOAuthClient(incoming, saved)`.
fn resolve_oauth(
    incoming: Option<OAuthInput>,
    saved: Option<&OAuthClient>,
) -> Check<Option<OAuthClient>> {
    let Some(incoming) = incoming else {
        return Ok(None);
    };
    let client_secret = match incoming.secret {
        Some(Secret::Keep) => match saved {
            Some(saved)
                if saved.client_id == incoming.client_id && saved.client_secret.is_some() =>
            {
                saved.client_secret.clone()
            }
            _ => return says(NO_CLIENT_SECRET),
        },
        Some(Secret::Text(text)) => Some(text),
        None => None,
    };
    let mut scopes: Vec<String> = Vec::new();
    for scope in incoming.scopes {
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    Ok(Some(OAuthClient {
        client_id: incoming.client_id,
        client_secret: client_secret.filter(|secret| !secret.is_empty()),
        scopes,
    }))
}

/// `enabledFor`, `runsOnFor`, `appsFor` and `botFor`.
fn settle(
    common: Common,
    mutation: bool,
    existing: Option<&Server>,
) -> (bool, Option<RunsOn>, bool, Option<String>) {
    let enabled = if mutation {
        existing.is_some_and(|existing| common.enabled.unwrap_or(existing.enabled))
    } else {
        common.enabled != Some(false)
    };
    let runs_on = match common.runs_on {
        Some(None) => None,
        Some(Some(runs_on)) => Some(runs_on),
        None if mutation => existing.and_then(|existing| existing.runs_on.clone()),
        None => None,
    };
    let apps_on = common.apps.unwrap_or(match existing {
        Some(existing) if mutation => !existing.apps_off,
        _ => true,
    });
    let bot = common.bot.or_else(|| {
        if mutation {
            existing.and_then(|existing| existing.bot.clone())
        } else {
            None
        }
    });
    (
        enabled,
        runs_on,
        !apps_on,
        bot.filter(|bot| !bot.is_empty()),
    )
}

fn parse_stdio(raw: &Js, mutation: bool, existing: Option<&Server>) -> Check<Server> {
    let entries = object(Some(raw))?;
    if let Some(kind) = zod::own(entries, "type")
        && kind.as_str() != Some("stdio")
    {
        return says(zod::invalid_option(&["stdio"]));
    }
    let command = trim(string(zod::own(entries, "command"))?);
    min_len(command, 1, None)?;
    max_len(command, 1_024)?;
    let mut args = Vec::new();
    if let Some(value) = zod::own(entries, "args") {
        let Js::Arr(items) = value else {
            return says(zod::invalid_type("array", Some(value)));
        };
        for item in items {
            let arg = string(Some(item))?;
            max_len(arg, 4_096)?;
            args.push(arg.to_owned());
        }
        if items.len() > MAX_ARGS {
            return says(zod::too_big("array", MAX_ARGS as f64, true));
        }
    }
    let incoming = zod::own(entries, "env")
        .map(|value| secret_record(value, mutation))
        .transpose()?
        .unwrap_or_default();
    let common = common(entries, mutation)?;
    strict(
        entries,
        &[
            "type",
            "command",
            "args",
            "env",
            "enabled",
            "resultBudget",
            "runsOn",
            "apps",
            "bot",
        ],
    )?;
    if incoming.len() > MAX_ENV {
        return says(format!("Use at most {MAX_ENV} environment variables."));
    }
    let saved = match existing.map(|existing| &existing.transport) {
        Some(Transport::Stdio { env, .. }) => Some(env.as_slice()),
        _ => None,
    };
    let env = resolve_secrets(incoming, saved)?;
    if let Some(error) = env.iter().find_map(|(name, value)| env_error(name, value)) {
        return says(error);
    }
    let result_budget = common.result_budget;
    let (enabled, runs_on, apps_off, bot) = settle(common, mutation, existing);
    Ok(Server {
        transport: Transport::Stdio {
            command: command.to_owned(),
            args,
            env,
        },
        enabled,
        result_budget,
        runs_on,
        apps_off,
        bot,
    })
}

fn parse_remote(raw: &Js, mutation: bool, existing: Option<&Server>) -> Check<Server> {
    let entries = object(Some(raw))?;
    let kind = match zod::own(entries, "type") {
        None => "http".to_owned(),
        Some(Js::Str(kind)) if kind == "http" || kind == "sse" => kind.clone(),
        Some(_) => return says(zod::invalid_option(&["http", "sse"])),
    };
    let url = trim(string(zod::own(entries, "url"))?);
    min_len(url, 1, None)?;
    max_len(url, 2_048)?;
    let incoming = zod::own(entries, "headers")
        .map(|value| secret_record(value, mutation))
        .transpose()?
        .unwrap_or_default();
    let oauth = zod::own(entries, "oauth")
        .map(|value| oauth_input(value, mutation))
        .transpose()?;
    let common = common(entries, mutation)?;
    strict(
        entries,
        &[
            "type",
            "url",
            "headers",
            "oauth",
            "enabled",
            "resultBudget",
            "runsOn",
            "apps",
            "bot",
        ],
    )?;
    if let Some(error) = url_error(url) {
        return says(error);
    }
    if incoming.len() > MAX_HEADERS {
        return says(format!("Use at most {MAX_HEADERS} headers."));
    }
    let (saved_headers, saved_oauth) = match existing.map(|existing| &existing.transport) {
        Some(Transport::Remote { headers, oauth, .. }) => {
            (Some(headers.as_slice()), oauth.as_ref())
        }
        _ => (None, None),
    };
    let headers = resolve_secrets(incoming, saved_headers)?;
    if let Some(error) = headers
        .iter()
        .find_map(|(name, value)| header_error(name, value))
    {
        return says(error);
    }
    let oauth = resolve_oauth(oauth, saved_oauth)?;
    let result_budget = common.result_budget;
    let (enabled, runs_on, apps_off, bot) = settle(common, mutation, existing);
    Ok(Server {
        transport: Transport::Remote {
            kind,
            url: url.to_owned(),
            headers,
            oauth,
        },
        enabled,
        result_budget,
        runs_on,
        apps_off,
        bot,
    })
}

/// `parseStoredMcpServer(name, raw)`.
pub fn parse_stored(name: &str, raw: &Js) -> Result<Server, Refused> {
    if let Some(error) = name_error(name) {
        return Err(error.into());
    }
    if looks_remote(raw) {
        parse_remote(raw, false, None)
    } else {
        parse_stdio(raw, false, None)
    }
}

/// `parseMcpServerMutation(name, raw, existing)`.
pub fn parse_mutation(name: &str, raw: &Js, existing: Option<&Server>) -> Result<Server, Refused> {
    if let Some(error) = name_error(name) {
        return Err(error.into());
    }
    if looks_remote(raw) {
        parse_remote(raw, true, existing)
    } else {
        parse_stdio(raw, true, existing)
    }
}

/// `{...picked}`: the listed keys of `record` whose value is not `undefined`, in the list's order.
pub fn pick(record: &Js, keys: &[&str]) -> Js {
    let Js::Obj(entries) = record else {
        return Js::Obj(Vec::new());
    };
    Js::Obj(
        keys.iter()
            .filter_map(|key| {
                zod::own(entries, key).map(|value| ((*key).to_owned(), value.clone()))
            })
            .collect(),
    )
}

/// `mcpServerBody(body)`: the fields Add server and Edit may set.
pub fn server_body(body: &Js) -> Js {
    pick(
        body,
        &[
            "command",
            "args",
            "env",
            "type",
            "url",
            "headers",
            "oauth",
            "enabled",
            "resultBudget",
            "runsOn",
        ],
    )
}

/// `listMcpServers(raw)`: the entries that parse, in JavaScript's key order.
pub fn list(servers: &[(String, Js)]) -> Vec<(String, Server)> {
    zod::keys(servers)
        .into_iter()
        .filter_map(|name| {
            let raw = zod::own(servers, name)?;
            parse_stored(name, raw)
                .ok()
                .map(|server| (name.to_owned(), server))
        })
        .collect()
}

/// The `bot` of a stored value as `countMcpServers` reads it.
fn owner_of(value: &Js) -> Option<&str> {
    match value {
        Js::Obj(entries) => match zod::own(entries, "bot") {
            Some(Js::Str(bot)) if !bot.is_empty() => Some(bot),
            _ => None,
        },
        _ => None,
    }
}

/// `mcpServerLimitError(current, adding)`.
pub fn limit_error<'a>(
    current: impl Iterator<Item = &'a Js>,
    adding: &[Option<&str>],
) -> Option<String> {
    let mut own: Vec<(String, usize)> = Vec::new();
    let mut shared = 0usize;
    let mut total = 0usize;
    let mut count = |bot: Option<&str>| {
        total += 1;
        match bot {
            Some(bot) => match own.iter_mut().find(|(name, _)| name == bot) {
                Some((_, n)) => *n += 1,
                None => own.push((bot.to_owned(), 1)),
            },
            None => shared += 1,
        }
    };
    for value in current {
        count(owner_of(value));
    }
    for bot in adding {
        count(bot.filter(|bot| !bot.is_empty()));
    }
    let most_own = own.iter().map(|(_, n)| *n).max().unwrap_or(0);
    if total > MAX_MCP_SERVERS_TOTAL {
        return Some(format!(
            "You can add at most {MAX_MCP_SERVERS_TOTAL} MCP servers in all."
        ));
    }
    if shared + most_own <= MAX_MCP_SERVERS {
        return None;
    }
    Some(if most_own > 0 {
        format!(
            "A bot can use at most {MAX_MCP_SERVERS} MCP servers: the shared ones plus its own."
        )
    } else {
        format!("You can add at most {MAX_MCP_SERVERS} MCP servers.")
    })
}

/// `JSON.parse(text)` where the text came from a request: `Ok(None)` where it throws, `Err` where this
/// port's reading could differ from it (a lone surrogate, a number past a double, a deep nesting).
pub fn parse_text(text: &str) -> Result<Option<Js>, String> {
    let checked = serde_json::from_str::<serde_json::Value>(text);
    let read = crate::memory_upkeep::json::parse(text);
    match (checked, read) {
        (Ok(_), Some(read)) => Ok(Some(read)),
        (Err(_), None) => Ok(None),
        (Ok(_), None) | (Err(_), Some(_)) => {
            Err("JSON this port does not read as JSON.parse does".to_owned())
        }
    }
}

/// `parseMcpServersImport(text)`: the servers in pasting order, or the words a refusal says.
pub fn parse_import(text: &str) -> Result<Vec<(String, Server)>, Refused> {
    let parsed = match parse_text(text) {
        Err(reason) => return Err(Refused::NotPorted(reason)),
        Ok(None) => return Err("That is not valid JSON.".into()),
        Ok(Some(parsed)) => parsed,
    };
    let Js::Obj(root) = &parsed else {
        return Err(
            "Expected an object like {\"mcpServers\": {\"name\": {\"command\": \"npx\", \"args\": [...]}}}."
                .into(),
        );
    };
    let entries: Vec<(String, Js)> = match zod::own(root, "mcpServers") {
        Some(Js::Obj(servers)) => servers.clone(),
        _ if matches!(zod::own(root, "command"), Some(Js::Str(_)))
            || matches!(zod::own(root, "url"), Some(Js::Str(_))) =>
        {
            let name = match zod::own(root, "name") {
                Some(Js::Str(name)) => name.clone(),
                _ => String::new(),
            };
            if name.is_empty() {
                return Err("A single server needs a \"name\".".into());
            }
            let rest: Vec<(String, Js)> = root
                .iter()
                .filter(|(key, value)| key != "name" && !matches!(value, Js::Undefined))
                .cloned()
                .collect();
            vec![(name, Js::Obj(rest))]
        }
        _ => root.clone(),
    };
    let names: Vec<String> = zod::keys(&entries).into_iter().map(str::to_owned).collect();
    if names.is_empty() {
        return Err("No servers found in that JSON.".into());
    }
    if names.len() > MAX_MCP_SERVERS {
        return Err(format!("Import at most {MAX_MCP_SERVERS} servers at once.").into());
    }
    let mut servers: Vec<(String, Server)> = Vec::new();
    for raw_name in names {
        let entry = zod::own(&entries, &raw_name);
        let name = slug_name(&raw_name);
        let Some(record @ Js::Obj(_)) = entry else {
            return Err(format!("\"{raw_name}\" is not a server entry.").into());
        };
        if servers.iter().any(|(taken, _)| *taken == name) {
            return Err(format!("\"{raw_name}\" appears twice.").into());
        }
        let picked = if looks_remote(record) {
            pick(record, &["type", "url", "headers", "resultBudget"])
        } else {
            pick(record, &["command", "args", "env", "resultBudget"])
        };
        match parse_mutation(&name, &picked, None) {
            Ok(server) => servers.push((name, server)),
            Err(Refused::Says(error)) => {
                return Err(format!("\"{raw_name}\": {error}").into());
            }
            Err(not_ported) => return Err(not_ported),
        }
    }
    Ok(servers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_as_the_original_makes_them() {
        assert_eq!(slug_name("  My Server!! "), "my-server");
        assert_eq!(slug_name("123"), "mcp-123");
        assert_eq!(slug_name("---"), "");
        assert_eq!(slug_name("Ünïcode ☃ name"), "n-code-name");
    }

    #[test]
    fn names_are_checked() {
        assert_eq!(
            name_error("data"),
            Some("That name is reserved by OpenMausBot.")
        );
        assert_eq!(name_error("Bad"), Some(NAME_ERROR));
        assert_eq!(name_error("good-name_1"), None);
    }
}
