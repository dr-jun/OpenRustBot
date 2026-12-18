//! The part of the Vault (`server/vault-store.ts`, K006) the MCP server routes use (F23): which saved
//! secrets each MCP server may read through a `vault:<id>` key (`mcpKeys`), a saved secret's value, and
//! the two writes those routes make (`grantMcpKeys`, `forgetMcpServer`).
//!
//! The files are the original's: `logins.json.enc` sealed under `logins-key` (a 64-hex-digit key; the
//! AES-256-GCM key is its SHA-256), `nonce(12) || ciphertext || tag(16)` holding
//! `JSON.stringify(file)`. A file this port cannot open reads as an empty Vault, as the original reads
//! it, and the next write replaces it. A write is the original's: the file as its schema keeps it (its
//! order, unknown keys left out), compact JSON, sealed with a new nonce, written whole with mode 0600;
//! the key is made when there is none.
//!
//! The logins and secrets Settings keeps (F24) are read and changed here as `server/vault-store.ts`
//! does: a login saved before logins had a site gets its site from [`crate::login_site`] as it is read.
//!
//! Not ported (refused as such): a write while `member-secrets.json.enc` exists (a Team Cloud's), a
//! file whose text is not UTF-8 or that JSON.parse would read differently, and the server named
//! `constructor` while keys are kept (the original reads `Object`'s constructor there).

use std::path::Path;

use sha2::{Digest, Sha256};

use crate::memory_upkeep::json::Js;
use crate::webhooks::seal::{hex, open_with, random_bytes, seal_with};
use crate::zod;

pub const LOGINS_FILE: &str = "logins.json.enc";
pub const LOGINS_KEY_FILE: &str = "logins-key";
pub const MEMBER_SECRETS_FILE: &str = "member-secrets.json.enc";

/// `LOGIN_FIELD_MAX`.
const LOGIN_FIELD_MAX: usize = 512;
/// `LOGIN_HOSTS_MAX`.
const LOGIN_HOSTS_MAX: usize = 20;
/// `VAULT_SECRET_NAME_MAX` (`CUSTOM_SECRET_LABEL_MAX`).
const SECRET_NAME_MAX: usize = 80;
/// `STORED_VAULT_VALUE_MAX_BYTES`.
const STORED_VALUE_MAX_BYTES: usize = 65_536;

/// A `vault:<id>` item id: a lowercase UUID or `linked-` and 32 hex digits (`isVaultItemId`).
pub fn is_item_id(value: &str) -> bool {
    uuid_at(value) == Some(value.len()) || linked_at(value) == Some(value.len())
}

/// Whether `id` names a linked password manager's item.
pub fn is_linked(id: &str) -> bool {
    id.starts_with("linked-")
}

fn lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

/// The length of a lowercase UUID at the start of `text`.
fn uuid_at(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.len() < 36 {
        return None;
    }
    for (i, b) in bytes[..36].iter().enumerate() {
        let ok = if matches!(i, 8 | 13 | 18 | 23) {
            *b == b'-'
        } else {
            lower_hex(*b)
        };
        if !ok {
            return None;
        }
    }
    Some(36)
}

/// The length of `linked-` and 32 hex digits at the start of `text`.
fn linked_at(text: &str) -> Option<usize> {
    let rest = text.strip_prefix("linked-")?;
    let bytes = rest.as_bytes();
    (bytes.len() >= 32 && bytes[..32].iter().all(|b| lower_hex(*b))).then_some(39)
}

/// The item id a pointer names at the start of `text` (`(uuid|linked-[0-9a-f]{32})`, the first that fits).
pub fn item_at(text: &str) -> Option<&str> {
    uuid_at(text)
        .or_else(|| linked_at(text))
        .map(|len| &text[..len])
}

/// What one key reads as.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyRead {
    Value(String),
    /// Not given to this server, or no longer in the Vault (`REMOVED`).
    Removed,
    /// A linked password manager's item given to this server: what it reads as is that manager's.
    Linked,
}

/// The Vault as one request reads it.
#[derive(Debug, Clone)]
pub struct Vault {
    /// The file as `fileSchema` keeps it; `None` is `EMPTY` (no file, or one that does not open).
    data: Option<Vec<(String, Js)>>,
    member_file: bool,
}

fn number(value: Option<&Js>) -> bool {
    matches!(value, Some(Js::Num(n)) if n.is_finite())
}

fn text(value: Option<&Js>, min: usize, max: Option<usize>) -> bool {
    match value {
        Some(Js::Str(text)) => {
            let length = zod::code_points(text);
            length >= min && max.is_none_or(|max| length <= max)
        }
        _ => false,
    }
}

fn optional(value: Option<&Js>, check: impl FnOnce(Option<&Js>) -> bool) -> bool {
    value.is_none() || check(value)
}

/// `botsSchema`: `"all"` or a list of strings.
fn bots(value: Option<&Js>) -> bool {
    match value {
        Some(Js::Str(all)) => all == "all",
        Some(Js::Arr(items)) => items.iter().all(|item| matches!(item, Js::Str(_))),
        _ => false,
    }
}

fn one_of(value: Option<&Js>, allowed: &[&str]) -> bool {
    matches!(value, Some(Js::Str(text)) if allowed.contains(&text.as_str()))
}

fn int_in(value: Option<&Js>, min: f64, max: f64) -> bool {
    matches!(value, Some(Js::Num(n)) if n.fract() == 0.0 && (min..=max).contains(n))
}

/// The keys of `entries` the schema names, in its order; `None` when `entries` is not an object.
fn kept(value: Option<&Js>, keys: &[&str]) -> Option<Vec<(String, Js)>> {
    let Some(Js::Obj(entries)) = value else {
        return None;
    };
    Some(
        keys.iter()
            .filter_map(|key| {
                zod::own(entries, key).map(|value| ((*key).to_owned(), value.clone()))
            })
            .collect(),
    )
}

/// A record's entries in JavaScript's order without `__proto__`, each value checked.
fn record(value: Option<&Js>, check: impl Fn(&Js) -> bool) -> Option<Vec<(String, Js)>> {
    let Some(Js::Obj(entries)) = value else {
        return None;
    };
    let mut out = Vec::new();
    for key in zod::keys(entries) {
        if key == "__proto__" {
            continue;
        }
        let item = zod::own(entries, key)?;
        if !check(item) {
            return None;
        }
        out.push((key.to_owned(), item.clone()));
    }
    Some(out)
}

/// `totpSchema`.
fn totp(value: &Js) -> Option<Js> {
    let Js::Obj(entries) = value else {
        return None;
    };
    let secret = match zod::own(entries, "secret") {
        Some(Js::Str(secret))
            if secret.len() >= 16
                && secret
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b)) =>
        {
            secret
        }
        _ => return None,
    };
    let _ = secret;
    let ok = one_of(
        zod::own(entries, "algorithm"),
        &["SHA1", "SHA256", "SHA512"],
    ) && int_in(zod::own(entries, "digits"), 6.0, 8.0)
        && int_in(zod::own(entries, "period"), 10.0, 300.0);
    ok.then(|| {
        Js::Obj(kept(Some(value), &["secret", "algorithm", "digits", "period"]).unwrap_or_default())
    })
}

/// `diskLoginSchema`: the login as the schema keeps it.
fn login(value: &Js) -> Option<Vec<(String, Js)>> {
    let Js::Obj(entries) = value else {
        return None;
    };
    let own = |key: &str| zod::own(entries, key);
    let hosts_ok = optional(own("hosts"), |hosts| match hosts {
        Some(Js::Arr(items)) => {
            (1..=LOGIN_HOSTS_MAX).contains(&items.len())
                && items.iter().all(|item| text(Some(item), 1, None))
        }
        _ => false,
    });
    let ok = text(own("id"), 1, None)
        && text(own("host"), 1, None)
        && optional(own("site"), |site| text(site, 1, None))
        && hosts_ok
        && optional(own("exactHost"), |flag| matches!(flag, Some(Js::Bool(_))))
        && text(own("username"), 0, Some(LOGIN_FIELD_MAX))
        && text(own("password"), 1, Some(LOGIN_FIELD_MAX))
        && one_of(own("source"), &["card", "settings"])
        && bots(own("bots"))
        && number(own("createdAt"))
        && number(own("updatedAt"))
        && optional(own("lastUsedAt"), number);
    if !ok {
        return None;
    }
    let totp = match own("totp") {
        None => None,
        Some(value) => Some(totp(value)?),
    };
    let mut out = kept(
        Some(value),
        &[
            "id",
            "host",
            "site",
            "hosts",
            "exactHost",
            "username",
            "password",
            "totp",
            "source",
            "bots",
            "createdAt",
            "updatedAt",
            "lastUsedAt",
        ],
    )?;
    if let Some(totp) = totp
        && let Some(slot) = out.iter_mut().find(|(key, _)| key == "totp")
    {
        slot.1 = totp;
    }
    Some(out)
}

/// `diskSecretSchema`.
fn secret(value: &Js) -> Option<Vec<(String, Js)>> {
    let Js::Obj(entries) = value else {
        return None;
    };
    let own = |key: &str| zod::own(entries, key);
    let value_ok = matches!(own("value"), Some(Js::Str(text)) if !text.is_empty() && text.len() <= STORED_VALUE_MAX_BYTES);
    let ok = text(own("id"), 1, None)
        && text(own("name"), 1, Some(SECRET_NAME_MAX))
        && value_ok
        && one_of(own("source"), &["card", "settings"])
        && bots(own("bots"))
        && optional(own("refOnly"), |flag| matches!(flag, Some(Js::Bool(true))))
        && number(own("createdAt"))
        && number(own("updatedAt"))
        && optional(own("lastUsedAt"), number);
    if !ok {
        return None;
    }
    kept(
        Some(value),
        &[
            "id",
            "name",
            "value",
            "source",
            "bots",
            "refOnly",
            "createdAt",
            "updatedAt",
            "lastUsedAt",
        ],
    )
}

/// An optional object section whose named keys are all non-empty strings but `connectedAt`, a number.
fn connection(value: Option<&Js>, keys: &[&str]) -> Option<Option<Js>> {
    let Some(value) = value else {
        return Some(None);
    };
    let Js::Obj(entries) = value else {
        return None;
    };
    let ok = keys.iter().all(|key| {
        if *key == "connectedAt" {
            number(zod::own(entries, key))
        } else {
            text(zod::own(entries, key), 1, None)
        }
    });
    ok.then(|| Some(Js::Obj(kept(Some(value), keys).unwrap_or_default())))
}

/// `fileSchema.parse(value)`: the file as the schema keeps it.
fn file(value: &Js) -> Option<Vec<(String, Js)>> {
    let Js::Obj(entries) = value else {
        return None;
    };
    let own = |key: &str| zod::own(entries, key);
    if !matches!(own("version"), Some(Js::Num(n)) if *n == 1.0) {
        return None;
    }
    let Some(Js::Arr(raw_logins)) = own("logins") else {
        return None;
    };
    let mut logins = Vec::new();
    for item in raw_logins {
        logins.push(Js::Obj(login(item)?));
    }
    let mut out = vec![
        ("version".to_owned(), Js::Num(1.0)),
        ("logins".to_owned(), Js::Arr(logins)),
    ];
    if let Some(value) = own("secrets") {
        let Js::Arr(items) = value else {
            return None;
        };
        let mut secrets = Vec::new();
        for item in items {
            secrets.push(Js::Obj(secret(item)?));
        }
        out.push(("secrets".to_owned(), Js::Arr(secrets)));
    }
    for (key, fields) in [
        ("onePassword", &["token", "connectedAt"][..]),
        (
            "bitwarden",
            &[
                "serverUrl",
                "clientId",
                "clientSecret",
                "password",
                "connectedAt",
            ][..],
        ),
        (
            "bitwardenSecrets",
            &["serverUrl", "accessToken", "connectedAt"][..],
        ),
    ] {
        if let Some(section) = connection(own(key), fields)? {
            out.push((key.to_owned(), section));
        }
    }
    for key in ["onePasswordGrants", "onePasswordItemGrants"] {
        if let Some(value) = own(key) {
            let grants = record(Some(value), |item| bots(Some(item)))?;
            out.push((key.to_owned(), Js::Obj(grants)));
        }
    }
    if let Some(value) = own("mcpKeys") {
        let keys = record(Some(value), |item| match item {
            Js::Arr(ids) => ids.iter().all(|id| text(Some(id), 1, None)),
            _ => false,
        })?;
        out.push(("mcpKeys".to_owned(), Js::Obj(keys)));
    }
    Some(out)
}

/// `stateKey(key)`: the AES key is the SHA-256 of the key file's text.
fn state_key(key: &str) -> [u8; 32] {
    Sha256::digest(key.as_bytes()).into()
}

/// `key(false)`: the trimmed key file when it is 64 lowercase hex digits.
fn read_key(dir: &Path) -> Option<String> {
    let bytes = std::fs::read(dir.join(LOGINS_KEY_FILE)).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let key = crate::js::trim(&text);
    (key.len() == 64 && key.bytes().all(lower_hex)).then(|| key.to_owned())
}

/// `writeFileAtomic(path, bytes, { mode: 0o600 })`.
fn write_bytes(path: &Path, contents: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    let tmp = path.with_file_name(format!(
        "{}.{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("vault"),
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let written = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.map_err(|error| error.to_string())
}

impl Vault {
    /// `read()`. `Err` names what this port does not read as the original does.
    pub fn read(dir: &Path) -> Result<Self, String> {
        let member_file = dir.join(MEMBER_SECRETS_FILE).exists();
        let path = dir.join(LOGINS_FILE);
        let mut vault = Vault {
            data: None,
            member_file,
        };
        let Ok(sealed) = std::fs::read(&path) else {
            return Ok(vault);
        };
        let Some(key) = read_key(dir) else {
            return Ok(vault);
        };
        if sealed.len() < 29 {
            return Ok(vault);
        }
        let Some(plain) = open_with(&state_key(&key), &sealed) else {
            return Ok(vault);
        };
        let plain = String::from_utf8(plain)
            .map_err(|_| "a Vault file whose text is not UTF-8".to_owned())?;
        let parsed = match crate::mcp::registry::parse_text(&plain) {
            Ok(Some(parsed)) => parsed,
            Ok(None) => return Ok(vault),
            Err(reason) => return Err(format!("a Vault file holding {reason}")),
        };
        vault.data = file(&parsed);
        Ok(vault)
    }

    fn section(&self, key: &str) -> Option<&Js> {
        self.data.as_deref().and_then(|data| zod::own(data, key))
    }

    /// `mcpServerKeys(server)`: the items this server may read a `vault:<id>` key from.
    pub fn server_keys(&self, server: &str) -> Result<Vec<String>, String> {
        let Some(Js::Obj(keys)) = self.section("mcpKeys") else {
            return Ok(Vec::new());
        };
        match zod::own(keys, server) {
            Some(Js::Arr(ids)) => Ok(ids
                .iter()
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect()),
            Some(_) => Ok(Vec::new()),
            None if crate::mcp::registry::INHERITED_NAMES.contains(&server) => Err(format!(
                "the Vault keys of a server named {server}, which every JavaScript object inherits"
            )),
            None => Ok(Vec::new()),
        }
    }

    /// `valueOf(server, item)` for the person (no bot): what the key reads as.
    pub fn key(&self, server: &str, item: &str) -> Result<KeyRead, String> {
        if !self.server_keys(server)?.iter().any(|given| given == item) {
            return Ok(KeyRead::Removed);
        }
        if is_linked(item) {
            return Ok(KeyRead::Linked);
        }
        let Some(Js::Arr(secrets)) = self.section("secrets") else {
            return Ok(KeyRead::Removed);
        };
        Ok(secrets
            .iter()
            .find_map(|secret| match secret {
                Js::Obj(fields) if zod::own(fields, "id").and_then(Js::as_str) == Some(item) => {
                    // A member's own secret is never a server's key (`secret.person`).
                    let person = zod::own(fields, "person").is_some_and(|person| match person {
                        Js::Null | Js::Undefined => false,
                        Js::Bool(flag) => *flag,
                        Js::Num(n) => *n != 0.0 && !n.is_nan(),
                        Js::Str(text) => !text.is_empty(),
                        Js::Arr(_) | Js::Obj(_) => true,
                    });
                    Some(
                        zod::own(fields, "value")
                            .and_then(Js::as_str)
                            .filter(|_| !person)
                            .map(str::to_owned),
                    )
                }
                _ => None,
            })
            .flatten()
            .map_or(KeyRead::Removed, KeyRead::Value))
    }

    /// Whether the original's write of this Vault can be made here.
    fn writable(&self) -> Result<(), String> {
        if self.member_file {
            return Err("rewriting the Vault next to a Team Cloud's member secrets".to_owned());
        }
        Ok(())
    }

    /// `grantMcpKeys(server, ids)`: `server` may read these items' keys from now on. `None`: nothing is
    /// written (no ids).
    pub fn granted(&self, server: &str, ids: &[String]) -> Result<Option<KeysWrite>, String> {
        if ids.is_empty() {
            return Ok(None);
        }
        let keys = match self.section("mcpKeys") {
            Some(Js::Obj(keys)) => keys.clone(),
            _ => Vec::new(),
        };
        let current: Vec<String> = match zod::own(&keys, server) {
            Some(Js::Arr(ids)) => ids
                .iter()
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect(),
            Some(_) => Vec::new(),
            // `const { [server]: current = [] } = mcpKeys ?? {}` takes what every object inherits, and
            // spreading it throws.
            None if crate::mcp::registry::INHERITED_NAMES.contains(&server) => {
                return Err(format!(
                    "granting Vault keys to a server named {server}, which every JavaScript object inherits"
                ));
            }
            None => Vec::new(),
        };
        self.writable()?;
        let mut union = current;
        for id in ids {
            if !union.contains(id) {
                union.push(id.clone());
            }
        }
        let mut next: Vec<(String, Js)> =
            keys.into_iter().filter(|(key, _)| key != server).collect();
        next.push((
            server.to_owned(),
            Js::Arr(union.iter().map(|id| Js::string(id)).collect()),
        ));
        Ok(Some(KeysWrite(Some(next))))
    }

    /// `forgetMcpServer(server)`: its keys go, and the whole section when it was the last. `None`:
    /// nothing is written (it had none).
    pub fn forgotten(&self, server: &str) -> Result<Option<KeysWrite>, String> {
        let Some(Js::Obj(keys)) = self.section("mcpKeys") else {
            return Ok(None);
        };
        // `data.mcpKeys?.[server]` finds what every object inherits too; the rewrite then keeps every key.
        if zod::own(keys, server).is_none()
            && !crate::mcp::registry::INHERITED_NAMES.contains(&server)
        {
            return Ok(None);
        }
        self.writable()?;
        let others: Vec<(String, Js)> = keys
            .iter()
            .filter(|(key, _)| key != server)
            .cloned()
            .collect();
        Ok(Some(KeysWrite((!others.is_empty()).then_some(others))))
    }

    /// The Vault as it reads once `write` is saved.
    pub fn after(&self, write: &KeysWrite) -> Vault {
        let mut data: Vec<(String, Js)> = self
            .data
            .clone()
            .unwrap_or_else(empty_file)
            .into_iter()
            .filter(|(key, _)| key != "mcpKeys")
            .collect();
        if let Some(keys) = &write.0 {
            data.push(("mcpKeys".to_owned(), Js::Obj(keys.clone())));
        }
        Vault {
            data: Some(data),
            member_file: self.member_file,
        }
    }

    /// `write(data)` with `mcpKeys` as `write` sets it.
    pub fn save(&self, dir: &Path, write: &KeysWrite) -> Result<(), String> {
        self.after(write).store(dir)
    }

    /// `write(data)`: the file as `fileSchema` keeps it (its sections in the schema's order, each login
    /// as `toDisk` leaves it), compact, sealed with a new nonce; the key is made when there is none.
    pub fn store(&self, dir: &Path) -> Result<(), String> {
        self.writable()?;
        let data = self.data.clone().unwrap_or_else(empty_file);
        let mut out: Vec<(String, Js)> = Vec::new();
        for key in SECTIONS {
            let Some(value) = zod::own(&data, key) else {
                continue;
            };
            let value = match (key, value) {
                ("logins", Js::Arr(logins)) => Js::Arr(
                    logins
                        .iter()
                        .map(|login| Login::from_disk(login).to_disk())
                        .collect(),
                ),
                _ => value.clone(),
            };
            out.push((key.to_owned(), value));
        }
        let text = Js::Obj(out).stringify(false);
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        let key = match read_key(dir) {
            Some(key) => key,
            None => {
                let key = hex(&random_bytes::<32>()?);
                write_bytes(&dir.join(LOGINS_KEY_FILE), format!("{key}\n").as_bytes())?;
                key
            }
        };
        let nonce = random_bytes::<12>()?;
        write_bytes(
            &dir.join(LOGINS_FILE),
            &seal_with(&state_key(&key), &nonce, text.as_bytes()),
        )
    }

    /// The Vault with `key` set to `value`, or without it (`None`).
    fn with(&self, key: &str, value: Option<Js>) -> Vault {
        let mut data: Vec<(String, Js)> = self
            .data
            .clone()
            .unwrap_or_else(empty_file)
            .into_iter()
            .filter(|(name, _)| name != key)
            .collect();
        if let Some(value) = value {
            data.push((key.to_owned(), value));
        }
        Vault {
            data: Some(data),
            member_file: self.member_file,
        }
    }

    /// Whether `secretValues()` has any: a saved login, a linked manager's connection or a secret.
    pub fn holds_values(&self) -> bool {
        !self.logins().is_empty()
            || ["onePassword", "bitwarden", "bitwardenSecrets"]
                .iter()
                .any(|key| self.connected(key))
            || self.secrets().is_some_and(|secrets| !secrets.is_empty())
    }

    /// Whether a Team Cloud's members' secrets file is there (`member-secrets.json.enc`).
    pub fn has_member_file(&self) -> bool {
        self.member_file
    }

    /// Whether the section holding a linked password manager's connection is saved: `onePassword`,
    /// `bitwarden` or `bitwardenSecrets`.
    pub fn connected(&self, key: &str) -> bool {
        self.section(key).is_some()
    }

    /// The Vault without a linked password manager's connection (`setOnePasswordToken(null)`,
    /// `setBitwardenCredentials(null)`, `setBitwardenSecretsCredentials(null)`).
    pub fn disconnected(&self, key: &str) -> Vault {
        self.with(key, None)
    }

    /// `onePasswordItemGrants()`.
    pub fn item_grants(&self) -> Vec<(String, Js)> {
        match self.section("onePasswordItemGrants") {
            Some(Js::Obj(grants)) => grants.clone(),
            _ => Vec::new(),
        }
    }

    /// `setOnePasswordItemGrants(grants)`: the section goes when it is empty.
    pub fn with_item_grants(&self, grants: Vec<(String, Js)>) -> Vault {
        self.with(
            "onePasswordItemGrants",
            (!grants.is_empty()).then_some(Js::Obj(grants)),
        )
    }

    /// The saved logins as the store holds them (`fromDisk`).
    pub fn logins(&self) -> Vec<Login> {
        match self.section("logins") {
            Some(Js::Arr(logins)) => logins.iter().map(Login::from_disk).collect(),
            _ => Vec::new(),
        }
    }

    pub fn with_logins(&self, logins: &[Login]) -> Vault {
        self.with(
            "logins",
            Some(Js::Arr(logins.iter().map(Login::to_disk).collect())),
        )
    }

    /// The saved secrets with their values, `None` when the file has no `secrets`.
    pub fn secrets(&self) -> Option<Vec<Js>> {
        match self.section("secrets") {
            Some(Js::Arr(secrets)) => Some(secrets.clone()),
            _ => None,
        }
    }

    pub fn with_secrets(&self, secrets: Vec<Js>) -> Vault {
        self.with("secrets", Some(Js::Arr(secrets)))
    }

    /// `serversUsingKey(id)`: the MCP servers given this item's key, in the record's order.
    pub fn servers_using_key(&self, id: &str) -> Vec<String> {
        let Some(Js::Obj(keys)) = self.section("mcpKeys") else {
            return Vec::new();
        };
        keys.iter()
            .filter(|(_, ids)| matches!(ids, Js::Arr(ids) if ids.iter().any(|item| item.as_str() == Some(id))))
            .map(|(server, _)| server.clone())
            .collect()
    }
}

/// `fileSchema`'s keys, in its order.
const SECTIONS: [&str; 9] = [
    "version",
    "logins",
    "secrets",
    "onePassword",
    "bitwarden",
    "bitwardenSecrets",
    "onePasswordGrants",
    "onePasswordItemGrants",
    "mcpKeys",
];

/// Who may use a login or a secret (`LoginBots`): every bot, or the ones named.
#[derive(Debug, Clone, PartialEq)]
pub enum Bots {
    All,
    Some(Vec<String>),
}

impl Bots {
    /// A stored `botsSchema` value.
    pub fn of(value: Option<&Js>) -> Bots {
        match value {
            Some(Js::Arr(items)) => Bots::Some(
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect(),
            ),
            _ => Bots::All,
        }
    }

    pub fn to_js(&self) -> Js {
        match self {
            Bots::All => Js::string("all"),
            Bots::Some(ids) => Js::Arr(ids.iter().map(|id| Js::string(id)).collect()),
        }
    }

    /// `sameBots(a, b)`.
    pub fn same(&self, other: &Bots) -> bool {
        match (self, other) {
            (Bots::Some(a), Bots::Some(b)) => {
                a.len() == b.len() && a.iter().all(|id| b.contains(id))
            }
            (a, b) => a == b,
        }
    }

    /// Every bot either names: `"all"` when either is.
    fn widened(&self, other: &Bots) -> Bots {
        match (self, other) {
            (Bots::Some(a), Bots::Some(b)) => {
                let mut ids = a.clone();
                for id in b {
                    if !ids.contains(id) {
                        ids.push(id.clone());
                    }
                }
                Bots::Some(ids)
            }
            _ => Bots::All,
        }
    }
}

/// One saved login with its secrets (`StoredLogin`). Server-only: no answer carries it whole.
#[derive(Debug, Clone)]
pub struct Login {
    pub id: String,
    pub site: String,
    pub hosts: Vec<String>,
    pub exact_host: bool,
    pub username: String,
    password: Js,
    totp: Option<Js>,
    source: Js,
    pub bots: Bots,
    created_at: Js,
    updated_at: Js,
    last_used_at: Option<Js>,
}

/// What a new login or a login saved again holds (`NewLogin`).
pub struct NewLogin {
    pub site: String,
    pub hosts: Vec<String>,
    pub exact_host: bool,
    pub username: String,
    pub password: String,
    pub totp: Option<Js>,
    pub bots: Bots,
}

/// What a change to a login sets (`LoginPatch`); `totp: Some(None)` takes the 2FA key off.
#[derive(Default)]
pub struct LoginPatch {
    pub site: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub totp: Option<Option<Js>>,
    pub bots: Option<Bots>,
    pub exact_host: Option<bool>,
}

/// What `update` did.
pub enum Updated {
    Missing,
    /// The login would move onto a site where the same account is already saved.
    Taken,
    Done(Box<Login>, Vault),
}

impl Login {
    /// `fromDisk(login)`: a login saved before logins had a site gets its first host's.
    fn from_disk(value: &Js) -> Login {
        let text = |key: &str| value.get(key).and_then(Js::as_str).unwrap_or("").to_owned();
        let host = text("host");
        let hosts = match value.get("hosts") {
            Some(Js::Arr(items)) => items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect(),
            _ => vec![host.clone()],
        };
        Login {
            id: text("id"),
            site: match value.get("site").and_then(Js::as_str) {
                Some(site) => site.to_owned(),
                None => crate::login_site::login_site(&host),
            },
            hosts,
            exact_host: matches!(value.get("exactHost"), Some(Js::Bool(true))),
            username: text("username"),
            password: value.get("password").cloned().unwrap_or(Js::Null),
            totp: value.get("totp").cloned(),
            source: value.get("source").cloned().unwrap_or(Js::Null),
            bots: Bots::of(value.get("bots")),
            created_at: value.get("createdAt").cloned().unwrap_or(Js::Null),
            updated_at: value.get("updatedAt").cloned().unwrap_or(Js::Null),
            last_used_at: value.get("lastUsedAt").cloned(),
        }
    }

    /// `toDisk(login)` as `diskLoginSchema` keeps it.
    fn to_disk(&self) -> Js {
        let mut out = vec![
            ("id".to_owned(), Js::string(&self.id)),
            (
                "host".to_owned(),
                self.hosts
                    .first()
                    .map_or(Js::Undefined, |host| Js::string(host)),
            ),
            ("site".to_owned(), Js::string(&self.site)),
            (
                "hosts".to_owned(),
                Js::Arr(self.hosts.iter().map(|host| Js::string(host)).collect()),
            ),
            ("exactHost".to_owned(), Js::Bool(self.exact_host)),
            ("username".to_owned(), Js::string(&self.username)),
            ("password".to_owned(), self.password.clone()),
        ];
        if let Some(totp) = &self.totp {
            out.push(("totp".to_owned(), totp.clone()));
        }
        out.push(("source".to_owned(), self.source.clone()));
        out.push(("bots".to_owned(), self.bots.to_js()));
        out.push(("createdAt".to_owned(), self.created_at.clone()));
        out.push(("updatedAt".to_owned(), self.updated_at.clone()));
        if let Some(at) = &self.last_used_at {
            out.push(("lastUsedAt".to_owned(), at.clone()));
        }
        Js::Obj(out)
    }

    /// `summarizeLogin(login)`: never its password or 2FA key.
    pub fn summary(&self) -> Js {
        let mut out = vec![
            ("id".to_owned(), Js::string(&self.id)),
            ("site".to_owned(), Js::string(&self.site)),
            (
                "hosts".to_owned(),
                Js::Arr(self.hosts.iter().map(|host| Js::string(host)).collect()),
            ),
            ("exactHost".to_owned(), Js::Bool(self.exact_host)),
            ("username".to_owned(), Js::string(&self.username)),
            ("hasTotp".to_owned(), Js::Bool(self.totp.is_some())),
            ("source".to_owned(), self.source.clone()),
            ("bots".to_owned(), self.bots.to_js()),
            ("createdAt".to_owned(), self.created_at.clone()),
        ];
        if let Some(at) = &self.last_used_at {
            out.push(("lastUsedAt".to_owned(), at.clone()));
        }
        Js::Obj(out)
    }

    /// `sameAccount(login, input)`: one username on one site, unless either is kept to hosts the other
    /// does not share.
    fn same_account(&self, username: &str, site: &str, hosts: &[String], exact_host: bool) -> bool {
        if self.username.to_lowercase() != username.to_lowercase() || self.site != site {
            return false;
        }
        (!self.exact_host && !exact_host) || self.hosts.iter().any(|host| hosts.contains(host))
    }
}

/// `[...new Set(hosts)].slice(0, LOGIN_HOSTS_MAX)`.
fn first_hosts(hosts: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for host in hosts {
        if !out.contains(&host) {
            out.push(host);
        }
    }
    out.truncate(LOGIN_HOSTS_MAX);
    out
}

impl Vault {
    /// `list()`: by site, then username, in `localeCompare`'s order.
    pub fn login_list(&self) -> Vec<Js> {
        let mut logins = self.logins();
        logins.sort_by(|a, b| {
            crate::message_file::locale_compare(&a.site, &b.site)
                .then_with(|| crate::message_file::locale_compare(&a.username, &b.username))
        });
        logins.iter().map(Login::summary).collect()
    }

    /// `create(input)`: the same account saved again replaces its password, adds its sign-in hosts and
    /// widens who may use it; being kept to exact hosts is never undone here.
    pub fn login_created(&self, input: NewLogin, id: String, at: f64) -> (Js, Vault) {
        self.login_created_with_source(input, id, at, "settings")
    }

    /// `create(input)` with an explicit `source` (`"settings"` or `"card"`).
    pub fn login_created_with_source(
        &self,
        input: NewLogin,
        id: String,
        at: f64,
        source: &str,
    ) -> (Js, Vault) {
        let mut logins = self.logins();
        let same = logins.iter().position(|login| {
            login.same_account(&input.username, &input.site, &input.hosts, input.exact_host)
        });
        if let Some(index) = same {
            let current = logins[index].clone();
            let updated = Login {
                username: input.username,
                password: Js::string(&input.password),
                bots: current.bots.widened(&input.bots),
                updated_at: Js::Num(at),
                hosts: first_hosts(current.hosts.iter().cloned().chain(input.hosts)),
                exact_host: current.exact_host || input.exact_host,
                totp: input.totp.or(current.totp.clone()),
                ..current
            };
            let summary = updated.summary();
            logins[index] = updated;
            return (summary, self.with_logins(&logins));
        }
        let login = Login {
            id,
            site: input.site,
            hosts: first_hosts(input.hosts),
            exact_host: input.exact_host,
            username: input.username,
            password: Js::string(&input.password),
            totp: input.totp,
            source: Js::string(source),
            bots: input.bots,
            created_at: Js::Num(at),
            updated_at: Js::Num(at),
            last_used_at: None,
        };
        let summary = login.summary();
        logins.push(login);
        (summary, self.with_logins(&logins))
    }

    /// `update(id, patch)`.
    pub fn login_updated(&self, id: &str, patch: LoginPatch, at: f64) -> Updated {
        let mut logins = self.logins();
        let Some(index) = logins.iter().position(|login| login.id == id) else {
            return Updated::Missing;
        };
        let current = logins[index].clone();
        let moved = patch
            .site
            .as_ref()
            .filter(|site| !current.hosts.contains(site));
        let mut next = current.clone();
        if let Some(site) = moved {
            next.site = crate::login_site::login_site(site);
            next.hosts = vec![site.clone()];
            next.exact_host = current.exact_host;
        }
        if let Some(username) = patch.username {
            next.username = username;
        }
        if let Some(password) = patch.password {
            next.password = Js::string(&password);
        }
        if let Some(bots) = patch.bots {
            next.bots = bots;
        }
        if let Some(exact_host) = patch.exact_host {
            next.exact_host = exact_host;
        }
        next.updated_at = Js::Num(at);
        match patch.totp {
            Some(None) => next.totp = None,
            Some(Some(totp)) => next.totp = Some(totp),
            None => {}
        }
        if moved.is_some()
            && logins.iter().any(|login| {
                login.id != id
                    && login.same_account(&next.username, &next.site, &next.hosts, next.exact_host)
            })
        {
            return Updated::Taken;
        }
        logins[index] = next.clone();
        Updated::Done(Box::new(next), self.with_logins(&logins))
    }

    /// `remove(id)`: `None` when there is no such login.
    pub fn login_removed(&self, id: &str) -> Option<Vault> {
        let logins = self.logins();
        logins.iter().any(|login| login.id == id).then(|| {
            let kept: Vec<Login> = logins.into_iter().filter(|login| login.id != id).collect();
            self.with_logins(&kept)
        })
    }
}

/// `EMPTY`: the file the original writes when it read none.
fn empty_file() -> Vec<(String, Js)> {
    vec![
        ("version".to_owned(), Js::Num(1.0)),
        ("logins".to_owned(), Js::Arr(Vec::new())),
    ]
}

/// A planned rewrite of the Vault: its `mcpKeys` section (`None`: no section).
#[derive(Debug, Clone, PartialEq)]
pub struct KeysWrite(Option<Vec<(String, Js)>>);

/// A Vault file sealed the original's way, for tests and seeds.
pub fn seal_file(key: &str, text: &str) -> Result<Vec<u8>, String> {
    Ok(seal_with(
        &state_key(key),
        &random_bytes::<12>()?,
        text.as_bytes(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_ids_are_the_originals() {
        assert!(is_item_id("0123abcd-0000-4000-8000-00000000abcd"));
        assert!(is_item_id(&format!("linked-{}", "a".repeat(32))));
        assert!(!is_item_id("0123ABCD-0000-4000-8000-00000000abcd"));
        assert!(!is_item_id("0123abcd-0000-4000-8000-00000000abcdx"));
        assert!(!is_item_id(&format!("linked-{}", "a".repeat(31))));
    }

    #[test]
    fn a_grant_reads_back_and_forgets() {
        let dir = std::env::temp_dir().join(format!("vault-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let id = "0123abcd-0000-4000-8000-00000000abcd".to_owned();
        let vault = Vault::read(&dir).unwrap();
        let write = vault
            .granted("notes", std::slice::from_ref(&id))
            .unwrap()
            .unwrap();
        vault.save(&dir, &write).unwrap();
        let vault = Vault::read(&dir).unwrap();
        assert_eq!(vault.server_keys("notes").unwrap(), vec![id.clone()]);
        assert_eq!(vault.key("notes", &id).unwrap(), KeyRead::Removed);
        let write = vault.forgotten("notes").unwrap().unwrap();
        vault.save(&dir, &write).unwrap();
        let vault = Vault::read(&dir).unwrap();
        assert!(vault.server_keys("notes").unwrap().is_empty());
        assert!(vault.section("mcpKeys").is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
