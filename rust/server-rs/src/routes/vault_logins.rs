//! Saved logins, the Vault's secrets and a bot's secure cards (feature F24):
//! - `/api/logins` and `/api/logins/…`, any method (`server/routes/logins.ts`, `server/bot-logins.ts`)
//! - `/api/vault` and `/api/vault/…`, any method (`server/routes/vault.ts`)
//! - `/api/bots/{bot}/secret-cards/{message}/(saved|use|save|provide|provided|resume|dismiss)`
//!   (`server/routes/secret-cards.ts`)
//!
//! The store is `server/vault-store.ts` ([`crate::vault`]). Off a Team Cloud every secret is the
//! install's and the owner reads them all (`TEAM_READER`). No answer ever carries a password, a 2FA key,
//! a token or a secret's value.
//!
//! Not ported (each answered 501, never some other way):
//! - anything that reaches 1Password, Bitwarden or Bitwarden Secrets Manager: connecting one, and every
//!   list, refresh, grant or status read while one is connected (the original reads its list again);
//!   signing the Bitwarden tool out while it is connected;
//! - a Vault change to a key an enabled command server reads while bots exist (its start check starts
//!   it), and what [`crate::vault`] names as not ported (a Team Cloud's members' secrets);
//! - every action on a secure card that is there (saving, using or listing saved secrets, the phone's
//!   sealed envelope, provided, resume, dismiss): they resume the bot's turn;
//! - paired sessions, and loopback callers that are not the owner.

use serde_json::json;

use crate::js::{trim, utf16_len};
use crate::memory_upkeep::json::Js;
use crate::turn::App;
use crate::vault::{Bots, LoginPatch, NewLogin, Updated, Vault};
use crate::zod;

use super::mcp_servers::{field, no_route, no_store, no_store_js, read_js_body};
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming};

const NOT_JSON: &str = "content-type must be application/json";
const METHOD: &str = "method not allowed";
const NO_LOGIN: &str = "no such login";
const NO_SECRET: &str = "no such secret";
/// `readBody(req, 16_384)` of the login and 1Password routes.
const BODY_LIMIT_BYTES: usize = 16_384;
/// `readBody(req, 262_144)` of `PUT /api/logins/1password/items`.
const ITEMS_BODY_LIMIT_BYTES: usize = 262_144;
/// `VAULT_VALUE_BODY_MAX_BYTES` while `DATA_FORMAT.writes` is 1.
const VAULT_BODY_LIMIT_BYTES: usize = 16_384;
/// `readBody(req)`.
const DEFAULT_BODY_LIMIT_BYTES: usize = 1_000_000;
/// `VAULT_VALUE_MAX_BYTES` while `DATA_FORMAT.writes` is 1 (`SECRET_VALUE_MAX_BYTES`).
const VALUE_MAX_BYTES: usize = 4_096;
/// `VAULT_SECRET_NAME_MAX`.
const NAME_MAX: usize = 80;
/// `LOGIN_FIELD_MAX`.
const FIELD_MAX: usize = 512;

const ONE_PASSWORD: &str = "/api/logins/1password";
const BITWARDEN: &str = "/api/logins/bitwarden";
const BITWARDEN_SECRETS: &str = "/api/logins/bitwarden-secrets";
const SECRETS: &str = "/api/vault/secrets";

/// `LOGIN_ERRORS`.
const SITE: &str = "Enter the address of the login page, such as accounts.example.com.";
const PASSWORD: &str = "Enter the password.";
const LONG: &str = "Usernames and passwords can be at most 512 characters.";
const TOTP: &str = "That 2FA key is not valid. Paste the setup key (letters A–Z and digits 2–7) or the otpauth:// address from the site's QR code.";
const BOTS: &str = "Choose every bot, or bots that exist.";
const TOKEN: &str = "Paste a 1Password service account token. It starts with ops_.";
const NOT_SERVICE_ACCOUNT: &str = "That is not a 1Password service account token: those start with ops_. Make one in 1Password under Developer → Service accounts. A Connect token, an account password or a Secret Key does not work here.";
const EXACT_HOST: &str = "exactHost must be true or false.";
const READ_ONLY: &str = "This login is in 1Password. Change or remove it there.";
const TAKEN: &str =
    "A login with this username is already saved for that site. Change or delete that one instead.";
const BITWARDEN_READ_ONLY: &str = "This login is in Bitwarden. Change or remove it there.";
const BITWARDEN_SERVER: &str = "Enter the Bitwarden server's address, starting with https://, such as https://vault.bitwarden.com.";
const BITWARDEN_CLIENT_ID: &str = "Paste the account's client_id from Bitwarden's Account settings → Security → Keys → View API key. It starts with user.";
const BITWARDEN_CLIENT_SECRET: &str =
    "Paste the account's client_secret from the same place, on its own.";
const BITWARDEN_PASSWORD: &str = "Enter the account's master password.";
const BITWARDEN_SECRETS_READ_ONLY: &str =
    "This login is in Bitwarden Secrets Manager. Change or remove it there.";
const BITWARDEN_ACCESS_TOKEN: &str = "Paste a machine account's access token from Bitwarden Secrets Manager → Machine accounts → Access tokens. It starts with 0.";
/// `VAULT_ERRORS`.
const SECRET_NAME: &str = "Give the secret a name of at most 80 characters.";
const SECRET_VALUE: &str = "Enter the secret. It can be at most 4096 bytes.";
/// `serverError.secret.missing`.
const CARD_MISSING: (&str, &str) = ("no such credential request", "serverError.secret.missing");

const ANY: Seg = Seg::Any(4096);

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "ANY /api/logins",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("logins")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.logins_route(&req)),
    },
    RouteSpec {
        label: "ANY /api/logins/*",
        method: None,
        pattern: RoutePattern::Prefix("/api/logins/"),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.logins_route(&req)),
    },
    RouteSpec {
        label: "ANY /api/vault",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("vault")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.vault_route(&req)),
    },
    RouteSpec {
        label: "ANY /api/vault/*",
        method: None,
        pattern: RoutePattern::Prefix("/api/vault/"),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.vault_route(&req)),
    },
    RouteSpec {
        label: "ANY /api/bots/{bot}/secret-cards/{message}/{action}",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), ANY, Seg::Lit("secret-cards"), ANY, ANY]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.secret_card(&req, params[0], params[1], params[2])
        }),
    },
];

/// `isJson(req)`: the media type of `content-type`, trimmed and in lower case, is JSON.
fn is_json(req: &Incoming<'_>) -> bool {
    let header = req.content_type.as_deref().unwrap_or("");
    let media = header.split(';').next().unwrap_or("");
    trim(media).to_lowercase() == "application/json"
}

/// `/^[\w-]{1,128}$/u`.
fn is_id(text: &str) -> bool {
    (1..=128).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `/^[\w-]+$/`.
fn is_word(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `/[\s]/u.test(text)`.
fn has_space(text: &str) -> bool {
    text.chars().any(crate::js::is_ws)
}

fn obj(entries: Vec<(&str, Js)>) -> Js {
    Js::Obj(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

fn not_connected() -> Js {
    obj(vec![("connected", Js::Bool(false))])
}

fn says(status: u16, error: &str) -> Answer {
    no_store(status, &json!({ "error": error }))
}

/// A refusal `readBody` throws, answered with the `cache-control` the route set first.
fn kept_no_store(answer: Answer) -> Answer {
    match answer {
        Answer::Json(status, body) => Answer::Bytes {
            status,
            headers: vec![
                ("cache-control".to_owned(), "no-store".to_owned()),
                ("content-type".to_owned(), "application/json".to_owned()),
            ],
            body: body.into_bytes(),
        },
        other => other,
    }
}

fn body_of(req: &Incoming<'_>, limit: usize) -> Result<Js, Answer> {
    read_js_body(req, limit).map_err(kept_no_store)
}

/// `body && typeof body === "object" && !Array.isArray(body)`.
fn is_record(body: &Js) -> bool {
    matches!(body, Js::Obj(_))
}

/// `body && typeof body === "object" ? body[key] : undefined` (an array reads nothing).
fn member<'a>(body: &'a Js, key: &str) -> Option<&'a Js> {
    match body {
        Js::Obj(_) => field(body, key),
        _ => None,
    }
}

/// A trimmed string member, or `""`.
fn trimmed(body: &Js, key: &str) -> String {
    match member(body, key) {
        Some(Js::Str(text)) => trim(text).to_owned(),
        _ => String::new(),
    }
}

/// `plainHost(url.hostname)` of a WHATWG URL.
fn url_host(url: &url::Url) -> Option<String> {
    url.host_str()
        .filter(|host| !host.is_empty())
        .map(crate::login_site::plain_host)
}

/// `/^[a-z][a-z\d+.-]*:/i`.
fn has_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    for c in chars {
        if c == ':' {
            return true;
        }
        if !(c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')) {
            return false;
        }
    }
    false
}

/// `normalizeLoginHost(raw)`: a login's host from a page address or a bare domain.
fn normalize_login_host(raw: Option<&Js>) -> Option<String> {
    let Some(Js::Str(raw)) = raw else {
        return None;
    };
    let text = trim(raw);
    if text.is_empty()
        || utf16_len(text) > 2048
        || text
            .chars()
            .any(|c| (c as u32) <= 0x20 || c == '\u{7f}' || c == '\\')
    {
        return None;
    }
    let address = if has_scheme(text) {
        text.to_owned()
    } else {
        format!("https://{text}")
    };
    let url = url::Url::parse(&address).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some_and(|password| !password.is_empty())
    {
        return None;
    }
    let host = url_host(&url)?;
    if !host.contains('.') && host != "localhost" && !host.starts_with('[') {
        return None;
    }
    Some(host)
}

/// `text.replace(/[\s-]/gu, "").replace(/=+$/u, "").toUpperCase()`.
fn base32_clean(text: &str) -> String {
    let kept: String = text
        .chars()
        .filter(|&c| c != '-' && !crate::js::is_ws(c))
        .collect();
    kept.trim_end_matches('=').to_uppercase()
}

/// `decodeBase32(text)`: its length in bytes, `None` when it is not base32 or ends in a part group.
fn base32_len(text: &str) -> Option<usize> {
    let clean = base32_clean(text);
    if clean.is_empty()
        || !clean
            .bytes()
            .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
    {
        return None;
    }
    let bits = clean.len() * 5;
    (bits % 8 < 5).then_some(bits / 8)
}

/// `parseTotpKey(raw)`: `{ secret, algorithm, digits, period }`.
fn parse_totp_key(raw: &Js) -> Option<Js> {
    let Js::Str(raw) = raw else {
        return None;
    };
    let text = trim(raw);
    if text.is_empty() || utf16_len(text) > 2048 {
        return None;
    }
    let mut secret = text.to_owned();
    let mut algorithm = "SHA1".to_owned();
    let mut digits = 6.0;
    let mut period = 30.0;
    if text.len() >= 8 && text[..8].eq_ignore_ascii_case("otpauth:") {
        let url = url::Url::parse(text).ok()?;
        if url.host_str().unwrap_or("").to_lowercase() != "totp" {
            return None;
        }
        let param = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        secret = param("secret").unwrap_or_default();
        let named = param("algorithm")
            .unwrap_or_else(|| "SHA1".to_owned())
            .to_uppercase()
            .replacen('-', "", 1);
        if !matches!(named.as_str(), "SHA1" | "SHA256" | "SHA512") {
            return None;
        }
        algorithm = named;
        digits = param("digits").map_or(6.0, |text| crate::themes::schema::string_to_number(&text));
        period =
            param("period").map_or(30.0, |text| crate::themes::schema::string_to_number(&text));
    }
    let integer = |n: f64| n.is_finite() && n.fract() == 0.0;
    if !integer(digits) || !(6.0..=8.0).contains(&digits) {
        return None;
    }
    if !integer(period) || !(10.0..=300.0).contains(&period) {
        return None;
    }
    if base32_len(&secret)? < 10 {
        return None;
    }
    Some(obj(vec![
        ("secret", Js::string(&base32_clean(&secret))),
        ("algorithm", Js::string(&algorithm)),
        ("digits", Js::Num(digits)),
        ("period", Js::Num(period)),
    ]))
}

/// `parseTotpField(value)`: absent leaves it (`None`), `""` or `null` clears it (`Some(None)`).
pub(super) fn parse_totp_field(value: Option<&Js>) -> Result<Option<Option<Js>>, &'static str> {
    match value {
        None => Ok(None),
        Some(Js::Null) => Ok(Some(None)),
        Some(Js::Str(text)) if trim(text).is_empty() => Ok(Some(None)),
        Some(other) => parse_totp_key(other).map(|key| Some(Some(key))).ok_or(TOTP),
    }
}

/// `parseLoginFields(body, { passwordRequired })`: the trimmed username and the password, when given.
pub(super) fn parse_login_fields(
    body: &Js,
    password_required: bool,
) -> Result<(Option<String>, Option<String>), &'static str> {
    let username = match field(body, "username") {
        None => None,
        Some(Js::Str(text)) => Some(text.clone()),
        Some(_) => return Err("username must be text"),
    };
    let password = match field(body, "password") {
        None => None,
        Some(Js::Str(text)) => Some(text.clone()),
        Some(_) => return Err(PASSWORD),
    };
    if password_required && password.as_deref().is_none_or(str::is_empty) {
        return Err(PASSWORD);
    }
    if password.as_deref() == Some("") {
        return Err(PASSWORD);
    }
    if username.as_deref().map_or(0, utf16_len) > FIELD_MAX
        || password.as_deref().map_or(0, utf16_len) > FIELD_MAX
    {
        return Err(LONG);
    }
    Ok((username.map(|name| trim(&name).to_owned()), password))
}

/// `exactHost` when given: a boolean.
fn exact_host_of(body: &Js) -> Result<Option<bool>, &'static str> {
    match field(body, "exactHost") {
        None => Ok(None),
        Some(Js::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(EXACT_HOST),
    }
}

/// `/^1password(?::|%3a)/iu` and its kin: `id` starts with `word` and a colon, in any case (`ſ` is an
/// `s` to `/iu`).
fn names_linked(id: &str, word: &str) -> bool {
    let mut chars = id.chars();
    for expected in word.chars() {
        match chars.next() {
            Some(c) if c.eq_ignore_ascii_case(&expected) => {}
            Some('\u{17f}') if expected == 's' => {}
            _ => return false,
        }
    }
    let rest = chars.as_str();
    rest.starts_with(':')
        || rest
            .get(..3)
            .is_some_and(|code| code.eq_ignore_ascii_case("%3a"))
}

/// `bitwardenServerUrl(raw)`: whether it is an https address with no user, query or fragment.
fn bitwarden_server_ok(raw: &str) -> bool {
    if utf16_len(raw) > 2048 {
        return false;
    }
    let Ok(url) = url::Url::parse(trim(raw)) else {
        return false;
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none_or(str::is_empty)
        && url.query().is_none_or(str::is_empty)
        && url.fragment().is_none_or(str::is_empty)
}

/// `parseBitwardenCredentials(body)`: the first thing that is not right.
fn bitwarden_refusal(body: &Js) -> Option<&'static str> {
    if !bitwarden_server_ok(&trimmed(body, "serverUrl")) {
        return Some(BITWARDEN_SERVER);
    }
    let client_id = trimmed(body, "clientId");
    let id_ok = client_id.strip_prefix("user.").is_some_and(|rest| {
        (1..=100).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    });
    if !id_ok {
        return Some(BITWARDEN_CLIENT_ID);
    }
    let client_secret = trimmed(body, "clientSecret");
    if client_secret.is_empty() || utf16_len(&client_secret) > 256 || has_space(&client_secret) {
        return Some(BITWARDEN_CLIENT_SECRET);
    }
    let password = match member(body, "password") {
        Some(Js::Str(text)) => text.as_str(),
        _ => "",
    };
    if password.is_empty() || utf16_len(password) > 1024 {
        return Some(BITWARDEN_PASSWORD);
    }
    None
}

/// `/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/iu`.
fn is_uuid_any_case(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// `parseAccessToken(raw)`: a version 0 access token with a 16-byte seed.
fn access_token_ok(raw: &str) -> bool {
    if utf16_len(raw) > 1024 {
        return false;
    }
    let parts: Vec<&str> = trim(raw).split(':').collect();
    if parts.len() != 2 {
        return false;
    }
    let head: Vec<&str> = parts[0].split('.').collect();
    if head.len() != 3
        || head[0] != "0"
        || !is_uuid_any_case(head[1])
        || head[2].is_empty()
        || has_space(head[2])
    {
        return false;
    }
    let seed = parts[1];
    let digits = seed.trim_end_matches('=');
    let padding = seed.len() - digits.len();
    let base64 = !digits.is_empty()
        && padding <= 2
        && digits
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/');
    base64 && digits.len() / 4 * 3 + [0, 0, 1, 2][digits.len() % 4] == 16
}

/// `parseBots(value, exists)`: `Ok(None)` when absent.
fn parse_bots(
    value: Option<&Js>,
    exists: &dyn Fn(&str) -> bool,
) -> Result<Option<Bots>, &'static str> {
    match value {
        None => Ok(None),
        Some(Js::Str(all)) if all == "all" => Ok(Some(Bots::All)),
        Some(Js::Arr(items))
            if items.len() <= 500
                && items
                    .iter()
                    .all(|item| matches!(item, Js::Str(id) if is_id(id) && exists(id))) =>
        {
            let mut ids: Vec<String> = Vec::new();
            for item in items {
                if let Js::Str(id) = item
                    && !ids.contains(id)
                {
                    ids.push(id.clone());
                }
            }
            Ok(Some(Bots::Some(ids)))
        }
        Some(_) => Err(BOTS),
    }
}

/// `vaultNameKey(name)`: NFKC, lower case, runs of anything but letters and digits as one space, trimmed.
fn vault_name_key(name: &str) -> String {
    use std::sync::OnceLock;
    use unicode_normalization::UnicodeNormalization;
    static OTHER: OnceLock<regex::Regex> = OnceLock::new();
    let other = OTHER.get_or_init(|| regex::Regex::new(r"[^\p{L}\p{N}]+").expect("pattern"));
    let lower = name.nfkc().collect::<String>().to_lowercase();
    trim(&other.replace_all(&lower, " ")).to_owned()
}

/// `parseName(raw)`: absent leaves it; control characters read as spaces.
fn parse_name(raw: Option<&Js>) -> Result<Option<String>, &'static str> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let name = match raw {
        Js::Str(text) => {
            let spaced: String = text
                .chars()
                .map(|c| {
                    if (c as u32) < 0x20 || c == '\u{7f}' {
                        ' '
                    } else {
                        c
                    }
                })
                .collect();
            trim(&spaced).to_owned()
        }
        _ => String::new(),
    };
    if !name.is_empty() && utf16_len(&name) <= NAME_MAX {
        Ok(Some(name))
    } else {
        Err(SECRET_NAME)
    }
}

/// `parseValue(raw)`: absent leaves it; trimmed, at most [`VALUE_MAX_BYTES`].
fn parse_value(raw: Option<&Js>) -> Result<Option<String>, &'static str> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let value = match raw {
        Js::Str(text) => trim(text).to_owned(),
        _ => String::new(),
    };
    if !value.is_empty() && value.len() <= VALUE_MAX_BYTES {
        Ok(Some(value))
    } else {
        Err(SECRET_VALUE)
    }
}

/// `summarizeSecret(secret)`: the secret without its value.
fn secret_summary(secret: &Js) -> Js {
    match secret {
        Js::Obj(fields) => Js::Obj(
            fields
                .iter()
                .filter(|(key, _)| key != "value")
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    }
}

fn secret_id(secret: &Js) -> Option<&str> {
    secret.get("id").and_then(Js::as_str)
}

/// `{ ...secret, [key]: value }` for a key the secret has, or appended.
fn set_field(secret: &Js, key: &str, value: Js) -> Js {
    let Js::Obj(fields) = secret else {
        return secret.clone();
    };
    let mut out = fields.clone();
    match out.iter_mut().find(|(name, _)| name == key) {
        Some((_, slot)) => *slot = value,
        None => out.push((key.to_owned(), value)),
    }
    Js::Obj(out)
}

impl App {
    fn bot_exists(&self, id: &str) -> bool {
        self.store().bot(id).is_some()
    }

    /// The Vault as this request reads it, when this port reads it as the original does.
    fn vault_now(&self) -> Result<Vault, String> {
        let vault = Vault::read(self.data_dir())?;
        if vault.has_member_file() {
            return Err("a Vault beside a Team Cloud's members' secrets".to_owned());
        }
        Ok(vault)
    }

    /// The linked password managers this Vault is connected to: their lists and status are theirs.
    fn managers_off(vault: &Vault) -> Result<(), String> {
        for (key, who) in [
            ("onePassword", "1Password"),
            ("bitwarden", "Bitwarden"),
            ("bitwardenSecrets", "Bitwarden Secrets Manager"),
        ] {
            if vault.connected(key) {
                return Err(format!(
                    "the Vault's lists while {who} is connected (read from it)"
                ));
            }
        }
        Ok(())
    }

    /// Writes `next`, then forgets the start checks of the MCP servers given `changed`'s key
    /// (`secretChanged` → `keyChanged`).
    fn vault_commit(&self, next: &Vault, changed: Option<&str>) -> Result<(), String> {
        let health = match changed {
            Some(item) => self.mcp_key_changed(next, item)?,
            None => None,
        };
        next.store(self.data_dir())?;
        if let Some(health) = health {
            health.save(self.data_dir());
        }
        Ok(())
    }

    pub(super) fn logins_route(&self, req: &Incoming<'_>) -> Answer {
        if !req.is_admin || req.is_paired_session || req.is_service {
            return Answer::NotPorted("saved logins for a caller that is not the owner".to_owned());
        }
        match self.logins_answer(req) {
            Ok(answer) => answer,
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    fn logins_answer(&self, req: &Incoming<'_>) -> Result<Answer, String> {
        let (path, method) = (req.path, req.method);
        let exists = |id: &str| self.bot_exists(id);
        if path == "/api/logins" && method == "GET" {
            let vault = self.vault_now()?;
            Self::managers_off(&vault)?;
            return Ok(no_store_js(
                200,
                &obj(vec![
                    ("logins", Js::Arr(vault.login_list())),
                    ("onePassword", not_connected()),
                    ("bitwarden", not_connected()),
                    ("bitwardenSecrets", not_connected()),
                ]),
            ));
        }
        if method != "GET" && method != "DELETE" && !is_json(req) {
            return Ok(says(415, NOT_JSON));
        }
        if path == ONE_PASSWORD && method == "POST" {
            let body = match body_of(req, BODY_LIMIT_BYTES) {
                Ok(body) => body,
                Err(answer) => return Ok(answer),
            };
            let token = trimmed(&body, "token");
            if token.is_empty() || utf16_len(&token) > 8192 || has_space(&token) {
                return Ok(says(400, TOKEN));
            }
            if !token.starts_with("ops_") {
                return Ok(says(400, NOT_SERVICE_ACCOUNT));
            }
            return Err("connecting 1Password, which reads its vaults".to_owned());
        }
        if path == format!("{ONE_PASSWORD}/refresh") && method == "POST" {
            let vault = self.vault_now()?;
            if vault.connected("onePassword") {
                return Err("reading 1Password's list again".to_owned());
            }
            return Ok(no_store_js(
                200,
                &obj(vec![("onePassword", not_connected())]),
            ));
        }
        if path == BITWARDEN_SECRETS || path.starts_with(&format!("{BITWARDEN_SECRETS}/")) {
            return self.bitwarden_secrets_route(req);
        }
        if path == BITWARDEN || path.starts_with(&format!("{BITWARDEN}/")) {
            return self.bitwarden_route(req);
        }
        if path == ONE_PASSWORD && method == "DELETE" {
            let vault = self.vault_now()?;
            self.vault_commit(&vault.disconnected("onePassword"), None)?;
            return Ok(no_store_js(
                200,
                &obj(vec![("onePassword", not_connected())]),
            ));
        }
        if let Some(vault_id) = path.strip_prefix(&format!("{ONE_PASSWORD}/vaults/"))
            && is_id(vault_id)
            && method == "PATCH"
        {
            let body = match body_of(req, BODY_LIMIT_BYTES) {
                Ok(body) => body,
                Err(answer) => return Ok(answer),
            };
            match parse_bots(member(&body, "bots"), &exists) {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return Ok(says(400, BOTS)),
            }
            if self.vault_now()?.connected("onePassword") {
                return Err("choosing the bots of a 1Password vault".to_owned());
            }
            return Ok(says(404, "no such vault"));
        }
        if let Some(rest) = path.strip_prefix(&format!("{ONE_PASSWORD}/items/"))
            && let Some((vault_id, item_id)) = rest.split_once('/')
            && is_id(vault_id)
            && is_id(item_id)
            && method == "PATCH"
        {
            let body = match body_of(req, BODY_LIMIT_BYTES) {
                Ok(body) => body,
                Err(answer) => return Ok(answer),
            };
            let value = member(&body, "bots");
            let bots = if matches!(value, Some(Js::Null)) {
                None
            } else {
                match parse_bots(value, &exists) {
                    Ok(Some(bots)) => Some(bots),
                    Ok(None) | Err(_) => return Ok(says(400, BOTS)),
                }
            };
            let vault = self.vault_now()?;
            if vault.connected("onePassword") {
                return Err("choosing the bots of a 1Password item".to_owned());
            }
            if bots.is_some() {
                // `readsItem` with no token: no item is read.
                return Ok(says(404, "no such item"));
            }
            let key = format!("{vault_id}:{item_id}");
            let grants: Vec<(String, Js)> = vault
                .item_grants()
                .into_iter()
                .filter(|(item, _)| *item != key)
                .collect();
            self.vault_commit(&vault.with_item_grants(grants), None)?;
            return Ok(no_store_js(
                200,
                &obj(vec![
                    ("logins", Js::Arr(Vec::new())),
                    ("onePassword", not_connected()),
                ]),
            ));
        }
        if path == format!("{ONE_PASSWORD}/items") && method == "PUT" {
            let body = match body_of(req, ITEMS_BODY_LIMIT_BYTES) {
                Ok(body) => body,
                Err(answer) => return Ok(answer),
            };
            let Some(Js::Obj(items)) = member(&body, "items") else {
                return Ok(says(400, "send items as an object of item ids to bots"));
            };
            let mut grants: Vec<(String, Js)> = Vec::new();
            for key in zod::keys(items) {
                let value = zod::own(items, key);
                let bots = parse_bots(value, &exists);
                let item_key = key
                    .split_once(':')
                    .is_some_and(|(vault_id, item_id)| is_id(vault_id) && is_id(item_id));
                match bots {
                    Ok(Some(bots)) if item_key => grants.push((key.to_owned(), bots.to_js())),
                    _ => return Ok(says(400, BOTS)),
                }
            }
            let count = grants.len();
            let vault = self.vault_now()?;
            let next = if matches!(field(&body, "keep"), Some(Js::Bool(true))) {
                let mut merged = vault.item_grants();
                for (key, value) in grants {
                    match merged.iter_mut().find(|(item, _)| *item == key) {
                        Some((_, slot)) => *slot = value,
                        None => merged.push((key, value)),
                    }
                }
                merged
            } else {
                grants
            };
            self.vault_commit(&vault.with_item_grants(next), None)?;
            return Ok(no_store_js(
                200,
                &obj(vec![("items", Js::Num(count as f64))]),
            ));
        }
        if path == ONE_PASSWORD || path.starts_with(&format!("{ONE_PASSWORD}/")) {
            return Ok(says(405, METHOD));
        }
        if path == "/api/logins" && method == "POST" {
            return self.login_create(req);
        }
        let id = path.get("/api/logins/".len()..).unwrap_or("");
        if names_linked(id, "1password") {
            return Ok(says(409, READ_ONLY));
        }
        if names_linked(id, "bitwarden") {
            return Ok(says(409, BITWARDEN_READ_ONLY));
        }
        if names_linked(id, "bitwarden-secrets") {
            return Ok(says(409, BITWARDEN_SECRETS_READ_ONLY));
        }
        if !is_id(id) {
            return Ok(says(404, NO_LOGIN));
        }
        if method == "DELETE" {
            let vault = self.vault_now()?;
            return Ok(match vault.login_removed(id) {
                Some(next) => {
                    self.vault_commit(&next, None)?;
                    no_store(200, &json!({ "ok": true }))
                }
                None => says(404, NO_LOGIN),
            });
        }
        if method != "PATCH" {
            return Ok(says(405, METHOD));
        }
        self.login_change(req, id)
    }

    fn login_create(&self, req: &Incoming<'_>) -> Result<Answer, String> {
        let body = match body_of(req, BODY_LIMIT_BYTES) {
            Ok(body) => body,
            Err(answer) => return Ok(answer),
        };
        if !is_record(&body) {
            return Ok(says(400, "send the login as a JSON object"));
        }
        let Some(host) = normalize_login_host(field(&body, "site")) else {
            return Ok(says(400, SITE));
        };
        let (username, password) = match parse_login_fields(&body, true) {
            Ok(fields) => fields,
            Err(error) => return Ok(says(400, error)),
        };
        let totp = match parse_totp_field(field(&body, "totp")) {
            Ok(totp) => totp,
            Err(error) => return Ok(says(400, error)),
        };
        let exists = |id: &str| self.bot_exists(id);
        let bots = match parse_bots(
            Some(field(&body, "bots").unwrap_or(&Js::string("all"))),
            &exists,
        ) {
            Ok(bots) => bots.unwrap_or(Bots::All),
            Err(error) => return Ok(says(400, error)),
        };
        let exact_host = match exact_host_of(&body) {
            Ok(flag) => flag == Some(true),
            Err(error) => return Ok(says(400, error)),
        };
        let vault = self.vault_now()?;
        let input = NewLogin {
            site: crate::login_site::login_site(&host),
            hosts: vec![host],
            exact_host,
            username: username.unwrap_or_default(),
            password: password.unwrap_or_default(),
            totp: totp.flatten(),
            bots,
        };
        let (login, next) =
            vault.login_created(input, crate::js::new_id(), crate::js::now_ms() as f64);
        self.vault_commit(&next, None)?;
        Ok(no_store_js(201, &obj(vec![("login", login)])))
    }

    fn login_change(&self, req: &Incoming<'_>, id: &str) -> Result<Answer, String> {
        let body = match body_of(req, BODY_LIMIT_BYTES) {
            Ok(body) => body,
            Err(answer) => return Ok(answer),
        };
        if !is_record(&body) {
            return Ok(says(400, "send the change as a JSON object"));
        }
        let (username, password) = match parse_login_fields(&body, false) {
            Ok(fields) => fields,
            Err(error) => return Ok(says(400, error)),
        };
        let totp = match parse_totp_field(field(&body, "totp")) {
            Ok(totp) => totp,
            Err(error) => return Ok(says(400, error)),
        };
        let exists = |id: &str| self.bot_exists(id);
        let bots = match parse_bots(field(&body, "bots"), &exists) {
            Ok(bots) => bots,
            Err(error) => return Ok(says(400, error)),
        };
        let exact_host = match exact_host_of(&body) {
            Ok(flag) => flag,
            Err(error) => return Ok(says(400, error)),
        };
        let site = match field(&body, "site") {
            None => None,
            Some(raw) => match normalize_login_host(Some(raw)) {
                Some(host) => Some(host),
                None => return Ok(says(400, SITE)),
            },
        };
        let vault = self.vault_now()?;
        let patch = LoginPatch {
            site,
            username,
            password,
            totp,
            bots,
            exact_host,
        };
        Ok(
            match vault.login_updated(id, patch, crate::js::now_ms() as f64) {
                Updated::Missing => says(404, NO_LOGIN),
                Updated::Taken => says(409, TAKEN),
                Updated::Done(login, next) => {
                    self.vault_commit(&next, None)?;
                    no_store_js(200, &obj(vec![("login", login.summary())]))
                }
            },
        )
    }

    fn bitwarden_secrets_route(&self, req: &Incoming<'_>) -> Result<Answer, String> {
        let (path, method) = (req.path, req.method);
        if path == format!("{BITWARDEN_SECRETS}/refresh") && method == "POST" {
            if self.vault_now()?.connected("bitwardenSecrets") {
                return Err("reading Bitwarden Secrets Manager's list again".to_owned());
            }
            return Ok(no_store_js(
                200,
                &obj(vec![("bitwardenSecrets", not_connected())]),
            ));
        }
        if path == BITWARDEN_SECRETS && method == "DELETE" {
            let vault = self.vault_now()?;
            self.vault_commit(&vault.disconnected("bitwardenSecrets"), None)?;
            return Ok(no_store_js(
                200,
                &obj(vec![("bitwardenSecrets", not_connected())]),
            ));
        }
        if path != BITWARDEN_SECRETS || method != "POST" {
            return Ok(says(405, METHOD));
        }
        let body = match body_of(req, BODY_LIMIT_BYTES) {
            Ok(body) => body,
            Err(answer) => return Ok(answer),
        };
        if !bitwarden_server_ok(&trimmed(&body, "serverUrl")) {
            return Ok(says(400, BITWARDEN_SERVER));
        }
        if !access_token_ok(&trimmed(&body, "accessToken")) {
            return Ok(says(400, BITWARDEN_ACCESS_TOKEN));
        }
        Err("connecting Bitwarden Secrets Manager, which reads its list".to_owned())
    }

    fn bitwarden_route(&self, req: &Incoming<'_>) -> Result<Answer, String> {
        let (path, method) = (req.path, req.method);
        if path == format!("{BITWARDEN}/refresh") && method == "POST" {
            if self.vault_now()?.connected("bitwarden") {
                return Err("reading Bitwarden's list again".to_owned());
            }
            return Ok(no_store_js(200, &obj(vec![("bitwarden", not_connected())])));
        }
        if path == BITWARDEN && method == "DELETE" {
            let vault = self.vault_now()?;
            if vault.connected("bitwarden") {
                return Err("signing the Bitwarden tool out".to_owned());
            }
            self.vault_commit(&vault.disconnected("bitwarden"), None)?;
            // `forgetBitwardenAppData`: the tool's settings folder goes.
            let app_data = self
                .data_dir()
                .join("tools")
                .join("bitwarden")
                .join("account");
            match std::fs::symlink_metadata(&app_data) {
                Ok(meta) if meta.is_dir() => {
                    std::fs::remove_dir_all(&app_data).map_err(|error| error.to_string())?;
                }
                Ok(_) => std::fs::remove_file(&app_data).map_err(|error| error.to_string())?,
                Err(_) => {}
            }
            return Ok(no_store_js(200, &obj(vec![("bitwarden", not_connected())])));
        }
        if path != BITWARDEN || method != "POST" {
            return Ok(says(405, METHOD));
        }
        let body = match body_of(req, BODY_LIMIT_BYTES) {
            Ok(body) => body,
            Err(answer) => return Ok(answer),
        };
        if let Some(error) = bitwarden_refusal(&body) {
            return Ok(says(400, error));
        }
        Err("connecting Bitwarden, which signs its tool in".to_owned())
    }

    pub(super) fn vault_route(&self, req: &Incoming<'_>) -> Answer {
        if !req.is_admin || req.is_paired_session || req.is_service {
            return Answer::NotPorted("the Vault for a caller that is not the owner".to_owned());
        }
        match self.vault_answer(req) {
            Ok(answer) => answer,
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    fn vault_answer(&self, req: &Incoming<'_>) -> Result<Answer, String> {
        let (path, method) = (req.path, req.method);
        if path == "/api/vault" {
            if method != "GET" {
                return Ok(says(405, METHOD));
            }
            let vault = self.vault_now()?;
            Self::managers_off(&vault)?;
            let mut secrets = vault.secrets().unwrap_or_default();
            secrets.sort_by(|a, b| {
                let name = |secret: &Js| {
                    secret
                        .get("name")
                        .and_then(Js::as_str)
                        .unwrap_or("")
                        .to_owned()
                };
                crate::message_file::locale_compare(&name(a), &name(b))
            });
            return Ok(no_store_js(
                200,
                &obj(vec![
                    ("logins", Js::Arr(vault.login_list())),
                    (
                        "secrets",
                        Js::Arr(secrets.iter().map(secret_summary).collect()),
                    ),
                    ("onePassword", not_connected()),
                    ("bitwarden", not_connected()),
                    ("bitwardenSecrets", not_connected()),
                ]),
            ));
        }
        if path != SECRETS && !path.starts_with(&format!("{SECRETS}/")) {
            return Ok(says(404, "not found"));
        }
        if method != "GET" && method != "DELETE" && !is_json(req) {
            return Ok(says(415, NOT_JSON));
        }
        if path == SECRETS {
            if method != "POST" {
                return Ok(says(405, METHOD));
            }
            return self.secret_add(req);
        }
        let id = &path[SECRETS.len() + 1..];
        let vault = self.vault_now()?;
        let secrets = vault.secrets();
        let readable = secrets
            .as_ref()
            .is_some_and(|secrets| secrets.iter().any(|secret| secret_id(secret) == Some(id)));
        if !is_id(id) || !readable {
            return Ok(says(404, NO_SECRET));
        }
        let secrets = secrets.unwrap_or_default();
        if method == "DELETE" {
            let kept: Vec<Js> = secrets
                .into_iter()
                .filter(|secret| secret_id(secret) != Some(id))
                .collect();
            let next = vault.with_secrets(kept);
            let keys_off = next.servers_using_key(id);
            self.vault_commit(&next, Some(id))?;
            let mut body = vec![("ok", Js::Bool(true))];
            if !keys_off.is_empty() {
                body.push((
                    "keysOff",
                    Js::Arr(keys_off.iter().map(|name| Js::string(name)).collect()),
                ));
            }
            return Ok(no_store_js(200, &obj(body)));
        }
        if method != "PATCH" {
            return Ok(says(405, METHOD));
        }
        let body = match body_of(req, VAULT_BODY_LIMIT_BYTES) {
            Ok(body) => body,
            Err(answer) => return Ok(answer),
        };
        if !is_record(&body) {
            return Ok(says(400, "send the change as a JSON object"));
        }
        let name = match parse_name(field(&body, "name")) {
            Ok(name) => name,
            Err(error) => return Ok(says(400, error)),
        };
        let value = match parse_value(field(&body, "value")) {
            Ok(value) => value,
            Err(error) => return Ok(says(400, error)),
        };
        let exists = |id: &str| self.bot_exists(id);
        let bots = match parse_bots(field(&body, "bots"), &exists) {
            Ok(bots) => bots,
            Err(error) => return Ok(says(400, error)),
        };
        let mut changed = None;
        let next: Vec<Js> = secrets
            .into_iter()
            .map(|secret| {
                if secret_id(&secret) != Some(id) {
                    return secret;
                }
                let mut next = secret;
                if let Some(name) = &name {
                    next = set_field(&next, "name", Js::string(name));
                }
                if let Some(value) = &value {
                    next = set_field(&next, "value", Js::string(value));
                }
                if let Some(bots) = &bots {
                    next = set_field(&next, "bots", bots.to_js());
                }
                next = set_field(&next, "updatedAt", Js::Num(crate::js::now_ms() as f64));
                changed = Some(next.clone());
                next
            })
            .collect();
        let Some(secret) = changed else {
            return Ok(says(404, NO_SECRET));
        };
        self.vault_commit(&vault.with_secrets(next), Some(id))?;
        Ok(no_store_js(
            200,
            &obj(vec![("secret", secret_summary(&secret))]),
        ))
    }

    fn secret_add(&self, req: &Incoming<'_>) -> Result<Answer, String> {
        let body = match body_of(req, VAULT_BODY_LIMIT_BYTES) {
            Ok(body) => body,
            Err(answer) => return Ok(answer),
        };
        if !is_record(&body) {
            return Ok(says(400, "send the secret as a JSON object"));
        }
        let Ok(Some(name)) = parse_name(field(&body, "name")) else {
            return Ok(says(400, SECRET_NAME));
        };
        let Ok(Some(value)) = parse_value(field(&body, "value")) else {
            return Ok(says(400, SECRET_VALUE));
        };
        let exists = |id: &str| self.bot_exists(id);
        let all = Js::string("all");
        let bots_value = match field(&body, "bots") {
            None | Some(Js::Null) => Some(&all),
            other => other,
        };
        let bots = match parse_bots(bots_value, &exists) {
            Ok(bots) => bots.unwrap_or(Bots::All),
            Err(error) => return Ok(says(400, error)),
        };
        let vault = self.vault_now()?;
        let secrets = vault.secrets().unwrap_or_default();
        let at = Js::Num(crate::js::now_ms() as f64);
        let Some(id_field) = field(&body, "id") else {
            // `saveSecret`: the same name for the same bots replaces its value.
            let key = vault_name_key(&name);
            let same = secrets.iter().position(|secret| {
                let stored = secret.get("name").and_then(Js::as_str).unwrap_or("");
                vault_name_key(stored) == key && Bots::of(secret.get("bots")).same(&bots)
            });
            if let Some(index) = same {
                let Js::Obj(fields) = &secrets[index] else {
                    return Err("a saved secret that is not an object".to_owned());
                };
                let rest = Js::Obj(
                    fields
                        .iter()
                        .filter(|(key, _)| key != "refOnly")
                        .cloned()
                        .collect(),
                );
                let updated = set_field(
                    &set_field(&rest, "value", Js::string(&value)),
                    "updatedAt",
                    at,
                );
                let mut next = secrets.clone();
                next[index] = updated.clone();
                let id = secret_id(&updated).unwrap_or("").to_owned();
                self.vault_commit(&vault.with_secrets(next), Some(&id))?;
                return Ok(no_store_js(
                    201,
                    &obj(vec![("secret", secret_summary(&updated))]),
                ));
            }
            let secret = obj(vec![
                ("id", Js::string(&crate::js::new_id())),
                ("name", Js::string(&name)),
                ("value", Js::string(&value)),
                ("source", Js::string("settings")),
                ("bots", bots.to_js()),
                ("createdAt", at.clone()),
                ("updatedAt", at),
            ]);
            let mut next = secrets;
            next.push(secret.clone());
            self.vault_commit(&vault.with_secrets(next), None)?;
            return Ok(no_store_js(
                201,
                &obj(vec![("secret", secret_summary(&secret))]),
            ));
        };
        let id = match id_field {
            Js::Str(id) if is_id(id) => id.clone(),
            _ => return Ok(says(400, "send the secret's id")),
        };
        // `receiveSecret`: a secret from this person's other computer keeps its id.
        let current = secrets
            .iter()
            .position(|secret| secret_id(secret) == Some(id.as_str()));
        let source = if matches!(field(&body, "source"), Some(Js::Str(source)) if source == "card")
        {
            "card"
        } else {
            "settings"
        };
        let mut fields = vec![
            ("id", Js::string(&id)),
            ("name", Js::string(&name)),
            ("value", Js::string(&value)),
            ("source", Js::string(source)),
            ("bots", bots.to_js()),
        ];
        if matches!(field(&body, "refOnly"), Some(Js::Bool(true))) {
            fields.push(("refOnly", Js::Bool(true)));
        }
        let before = current.map(|index| &secrets[index]);
        fields.push((
            "createdAt",
            before
                .and_then(|secret| secret.get("createdAt").cloned())
                .unwrap_or_else(|| at.clone()),
        ));
        fields.push(("updatedAt", at));
        if let Some(used) = before.and_then(|secret| secret.get("lastUsedAt").cloned()) {
            fields.push(("lastUsedAt", used));
        }
        let received = obj(fields);
        let mut next = secrets.clone();
        match current {
            Some(index) => next[index] = received.clone(),
            None => next.push(received.clone()),
        }
        self.vault_commit(&vault.with_secrets(next), Some(&id))?;
        Ok(no_store_js(
            201,
            &obj(vec![("secret", secret_summary(&received))]),
        ))
    }

    pub(super) fn secret_card(
        &self,
        req: &Incoming<'_>,
        bot: &str,
        message: &str,
        action: &str,
    ) -> Answer {
        match self.secret_card_answer(req, bot, message, action) {
            Ok(answer) => answer,
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    /// `secretMessage(bot, threadId, message)` is there: a secure card this port does not act on.
    fn card_there(&self, thread_id: &str, message: &str) -> Result<bool, String> {
        if thread_id.is_empty() {
            return Ok(false);
        }
        let found = self.store().read_message(thread_id, message)?;
        Ok(found.is_some_and(|found| {
            found.get("kind").and_then(|kind| kind.as_str()) == Some("secret")
                && found.get("secret").is_some_and(|secret| !secret.is_null())
        }))
    }

    fn secret_card_answer(
        &self,
        req: &Incoming<'_>,
        bot: &str,
        message: &str,
        action: &str,
    ) -> Result<Answer, String> {
        let method = req.method;
        if !is_word(bot) || !is_word(message) {
            return Ok(no_route(req));
        }
        let missing = || {
            super::json_answer(
                404,
                json!({ "error": CARD_MISSING.0, "errorKey": CARD_MISSING.1 }),
            )
        };
        let thread_of = |body: &Js| -> Result<String, String> {
            Ok(match member(body, "threadId") {
                None | Some(Js::Null) => String::new(),
                Some(Js::Str(text)) => text.clone(),
                Some(Js::Num(n)) => crate::memory_upkeep::json::Js::Num(*n).stringify(false),
                Some(Js::Bool(flag)) => flag.to_string(),
                Some(_) => return Err("a card's threadId that is not text".to_owned()),
            })
        };
        let card = |thread_id: &str| -> Result<Answer, String> {
            if self.card_there(thread_id, message)? {
                Err(format!(
                    "acting on a secure card ({action}), which resumes the bot's turn"
                ))
            } else {
                Ok(missing())
            }
        };
        match (action, method) {
            ("saved", "GET") => {
                let thread_id = super::param(req.query, "threadId").unwrap_or_default();
                card(&thread_id)
            }
            ("use" | "save", "POST") => {
                if !is_json(req) {
                    return Ok(super::refuse(415, NOT_JSON));
                }
                let limit = if action == "use" {
                    BODY_LIMIT_BYTES
                } else {
                    VAULT_BODY_LIMIT_BYTES
                };
                let body = match read_js_body(req, limit) {
                    Ok(body) => body,
                    Err(answer) => return Ok(answer),
                };
                card(&thread_of(&body)?)
            }
            ("provide", "POST") => {
                if !req.companion {
                    return Ok(super::refuse(
                        403,
                        "Secure phone entry must come from a paired phone",
                    ));
                }
                Err("a paired phone's sealed secret".to_owned())
            }
            ("provided" | "resume" | "dismiss", "POST") => {
                let body = match read_js_body(req, DEFAULT_BODY_LIMIT_BYTES) {
                    Ok(body) => body,
                    Err(answer) => return Ok(answer),
                };
                if matches!(body, Js::Null) {
                    return Err("a card answer whose body is null".to_owned());
                }
                card(&thread_of(&body)?)
            }
            _ => Ok(no_route(req)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_hosts_read_as_the_originals() {
        let host = |text: &str| normalize_login_host(Some(&Js::string(text)));
        assert_eq!(
            host("accounts.example.com").as_deref(),
            Some("accounts.example.com")
        );
        assert_eq!(
            host("https://Login.Example.COM./x?y").as_deref(),
            Some("login.example.com")
        );
        assert_eq!(host("http://localhost:3000").as_deref(), Some("localhost"));
        assert_eq!(host("http://[::1]:8080/").as_deref(), Some("[::1]"));
        assert_eq!(host("intranet"), None);
        assert_eq!(host("ftp://example.com"), None);
        assert_eq!(host("https://user@example.com"), None);
        assert_eq!(host("example.com:8080"), None);
        assert_eq!(host("exa mple.com"), None);
    }

    #[test]
    fn totp_keys_read_as_the_originals() {
        let key = |text: &str| parse_totp_key(&Js::string(text)).map(|key| key.stringify(false));
        assert_eq!(
            key("jbsw y3dp-ehpk 3pxp").as_deref(),
            Some(r#"{"secret":"JBSWY3DPEHPK3PXP","algorithm":"SHA1","digits":6,"period":30}"#)
        );
        assert_eq!(
            key("otpauth://totp/x?secret=JBSWY3DPEHPK3PXP&algorithm=sha-256&digits=8&period=60")
                .as_deref(),
            Some(r#"{"secret":"JBSWY3DPEHPK3PXP","algorithm":"SHA256","digits":8,"period":60}"#)
        );
        assert_eq!(key("otpauth://hotp/x?secret=JBSWY3DPEHPK3PXP"), None);
        assert_eq!(key("JBSWY3DP"), None);
        assert_eq!(key("JBSWY3DPEHPK3PX1"), None);
    }

    #[test]
    fn secret_names_compare_as_the_originals() {
        assert_eq!(
            vault_name_key("Stripe secret key"),
            vault_name_key("stripe-secret-key")
        );
        assert_eq!(vault_name_key("  ＡＰＩ__Key!! "), "api key");
    }

    #[test]
    fn access_tokens_are_checked_as_the_original_checks_them() {
        let seed = "AAAAAAAAAAAAAAAAAAAAAA==";
        assert!(access_token_ok(&format!(
            "0.0123abcd-0000-4000-8000-00000000ABCD.secret:{seed}"
        )));
        assert!(!access_token_ok(&format!(
            "1.0123abcd-0000-4000-8000-00000000abcd.secret:{seed}"
        )));
        assert!(!access_token_ok(
            "0.0123abcd-0000-4000-8000-00000000abcd.secret:AAAA"
        ));
        assert!(names_linked("1PASSWORD%3Aabc", "1password"));
        assert!(names_linked("bitwarden-ſecrets:x", "bitwarden-secrets"));
        assert!(!names_linked("bitwarden-secrets:x", "bitwarden"));
    }
}
