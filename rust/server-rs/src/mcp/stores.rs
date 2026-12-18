//! The files beside `config.json` the MCP server routes read and change (F23):
//!
//! - `mcp-oauth.json`: each URL server's sign-in (`server/mcp-oauth-store.ts`), read through on every
//!   call; a file the schema refuses reads as none, and a change writes the file as the schema keeps it
//!   (`JSON.stringify(data, null, 2)`, mode 0600).
//! - `mcp-app-catalog.json`: which servers have apps (`server/mcp-app-catalog.ts`), an entry belonging
//!   to the configuration it was learned from (a SHA-256 of what runs).
//! - `mcp-health.json`: whether each command server starts (`server/mcp-health.ts`), held as it was read
//!   when the server started.

use std::path::Path;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::memory_upkeep::json::Js;
use crate::zod;

use super::registry::parse_text;

pub const OAUTH_FILE: &str = "mcp-oauth.json";
pub const CATALOG_FILE: &str = "mcp-app-catalog.json";
pub const HEALTH_FILE: &str = "mcp-health.json";
/// `MCP_RESTART_ENV`.
const RESTART_ENV: &str = "OMB_MCP_RESTART";

/// A file read as JSON.parse reads it: `Ok(None)` for none or one that does not parse.
fn read_json(path: &Path) -> Result<Option<Js>, String> {
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes).map_err(|_| {
        format!(
            "a {} that is not UTF-8 text",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
        )
    })?;
    parse_text(&text).map_err(|reason| {
        format!(
            "a {} holding {reason}",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
        )
    })
}

/// `isRecord(value)`: a plain object.
fn record_entries(value: Option<&Js>) -> Option<&[(String, Js)]> {
    match value {
        Some(Js::Obj(entries)) => Some(entries),
        _ => None,
    }
}

fn optional_text(value: Option<&Js>) -> bool {
    value.is_none_or(|value| matches!(value, Js::Str(_)))
}

/// `recordSchema` of one sign-in, in its order, unknown keys left out.
fn oauth_record(value: &Js) -> Option<Js> {
    let entries = record_entries(Some(value))?;
    let own = |key: &str| zod::own(entries, key);
    let one_of = |key: &str, allowed: &[&str]| {
        own(key)
            .is_none_or(|value| matches!(value, Js::Str(text) if allowed.contains(&text.as_str())))
    };
    let tokens = match own("tokens") {
        None => None,
        Some(tokens) => {
            let fields = record_entries(Some(tokens))?;
            let get = |key: &str| zod::own(fields, key);
            let filled =
                |value: Option<&Js>| matches!(value, Some(Js::Str(text)) if !text.is_empty());
            let ok = filled(get("access"))
                && get("refresh").is_none_or(|refresh| filled(Some(refresh)))
                && get("expiresAt").is_none_or(|at| matches!(at, Js::Num(n) if n.is_finite()))
                && optional_text(get("scope"));
            if !ok {
                return None;
            }
            Some(Js::Obj(
                ["access", "refresh", "expiresAt", "scope"]
                    .iter()
                    .filter_map(|key| get(key).map(|value| ((*key).to_owned(), value.clone())))
                    .collect(),
            ))
        }
    };
    let ok = matches!(own("url"), Some(Js::Str(_)))
        && matches!(own("state"), Some(Js::Str(state)) if state == "needs-sign-in" || state == "signed-in")
        && [
            "issuer",
            "clientId",
            "clientSecret",
            "redirectUri",
            "tokenEndpoint",
            "revocationEndpoint",
        ]
        .iter()
        .all(|key| optional_text(own(key)))
        && one_of("tokenAuth", &["client_secret_post", "client_secret_basic"]);
    if !ok {
        return None;
    }
    let mut out: Vec<(String, Js)> = [
        "url",
        "state",
        "issuer",
        "clientId",
        "clientSecret",
        "tokenAuth",
        "redirectUri",
        "tokenEndpoint",
        "revocationEndpoint",
    ]
    .iter()
    .filter_map(|key| own(key).map(|value| ((*key).to_owned(), value.clone())))
    .collect();
    if let Some(tokens) = tokens {
        out.push(("tokens".to_owned(), tokens));
    }
    Some(Js::Obj(out))
}

/// A record's entries in JavaScript's order without `__proto__`, each value read by `read`.
fn record_of(value: Option<&Js>, read: impl Fn(&Js) -> Option<Js>) -> Option<Vec<(String, Js)>> {
    let entries = record_entries(value)?;
    let mut out = Vec::new();
    for key in zod::keys(entries) {
        if key == "__proto__" {
            continue;
        }
        let item = zod::own(entries, key)?;
        out.push((key.to_owned(), read(item)?));
    }
    Some(out)
}

/// `mcp-oauth.json` as `McpOAuthStore.read()` gives it.
#[derive(Debug, Clone, Default)]
pub struct OAuthStore {
    servers: Vec<(String, Js)>,
    spent_refresh: Vec<(String, Js)>,
}

impl OAuthStore {
    pub fn read(dir: &Path) -> Result<Self, String> {
        let Some(parsed) = read_json(&dir.join(OAUTH_FILE))? else {
            return Ok(Self::default());
        };
        let Some(entries) = record_entries(Some(&parsed)) else {
            return Ok(Self::default());
        };
        let servers = match zod::own(entries, "servers") {
            None => Some(Vec::new()),
            value => record_of(value, oauth_record),
        };
        let spent_refresh = match zod::own(entries, "spentRefresh") {
            None => Some(Vec::new()),
            value => record_of(value, |item| match item {
                Js::Str(text) if !text.is_empty() => Some(item.clone()),
                _ => None,
            }),
        };
        Ok(match (servers, spent_refresh) {
            (Some(servers), Some(spent_refresh)) => Self {
                servers,
                spent_refresh,
            },
            _ => Self::default(),
        })
    }

    /// `get(name, url)`: the sign-in kept for the entry at this address.
    pub fn get(&self, name: &str, url: &str) -> Option<&[(String, Js)]> {
        let fields = record_entries(zod::own(&self.servers, name))?;
        (zod::own(fields, "url").and_then(Js::as_str) == Some(url)).then_some(fields)
    }

    /// `authState(name, url)`.
    pub fn auth_state(&self, name: &str, url: &str) -> &'static str {
        let Some(fields) = self.get(name, url) else {
            return "none";
        };
        if zod::own(fields, "state").and_then(Js::as_str) == Some("signed-in")
            && zod::own(fields, "tokens").is_some()
        {
            "signed-in"
        } else {
            "needs-sign-in"
        }
    }

    /// Whether signing out of this entry sends its token to its provider to be revoked (`signOut`).
    pub fn revokes(&self, name: &str, url: &str) -> bool {
        let Some(fields) = self.get(name, url) else {
            return false;
        };
        let endpoint = matches!(zod::own(fields, "revocationEndpoint"), Some(Js::Str(text)) if !text.is_empty());
        let token = record_entries(zod::own(fields, "tokens")).is_some_and(|tokens| {
            ["refresh", "access"]
                .iter()
                .find_map(|key| zod::own(tokens, key))
                .is_some_and(|token| matches!(token, Js::Str(text) if !text.is_empty()))
        });
        endpoint && token
    }

    /// `delete(name)`: the store without this server's sign-in, or none when it holds nothing of it (and
    /// nothing is written).
    pub fn without(&self, name: &str) -> Option<Self> {
        let held = |entries: &[(String, Js)]| zod::own(entries, name).is_some();
        if !held(&self.servers) && !held(&self.spent_refresh) {
            return None;
        }
        let without = |entries: &[(String, Js)]| {
            entries
                .iter()
                .filter(|(key, _)| key != name)
                .cloned()
                .collect::<Vec<_>>()
        };
        Some(Self {
            servers: without(&self.servers),
            spent_refresh: without(&self.spent_refresh),
        })
    }

    /// `write(data)`: `JSON.stringify(data, null, 2)`, mode 0600.
    pub fn save(&self, dir: &Path) -> Result<(), String> {
        let data = Js::Obj(vec![
            ("servers".to_owned(), Js::Obj(self.servers.clone())),
            (
                "spentRefresh".to_owned(),
                Js::Obj(self.spent_refresh.clone()),
            ),
        ]);
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        crate::store::write_atomic(&dir.join(OAUTH_FILE), &data.stringify(true))
    }
}

/// `mcp-app-catalog.json`'s entries that read as entries (`isEntry`), in the file's order.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    entries: Vec<(String, Js)>,
}

fn is_entry(value: &Js) -> bool {
    let Some(entries) = record_entries(Some(value)) else {
        return false;
    };
    let own = |key: &str| zod::own(entries, key);
    matches!(own("hash"), Some(Js::Str(_)))
        && matches!(own("apps"), Some(Js::Bool(_)))
        && matches!(own("uiExtension"), Some(Js::Str(state)) if ["ok", "refused", "unknown"].contains(&state.as_str()))
        && matches!(own("tools"), Some(Js::Obj(_)))
        && matches!(own("at"), Some(Js::Num(_)))
}

/// `mcpServerConfigHash(server)` of a stored value as it is (headers and the restart count left out).
pub fn config_hash(raw: &Js) -> String {
    let fields: &[(String, Js)] = match raw {
        Js::Obj(entries) => entries,
        _ => &[],
    };
    let own = |key: &str| zod::own(fields, key);
    let identity = match own("url") {
        Some(url @ Js::Str(_)) => Js::Obj(vec![
            (
                "type".to_owned(),
                Js::string(
                    if matches!(own("type"), Some(Js::Str(kind)) if kind == "sse") {
                        "sse"
                    } else {
                        "http"
                    },
                ),
            ),
            ("url".to_owned(), url.clone()),
        ]),
        _ => {
            let env: Vec<(String, Js)> = match own("env") {
                Some(Js::Obj(env)) => env
                    .iter()
                    .filter(|(key, value)| key != RESTART_ENV && !matches!(value, Js::Undefined))
                    .cloned()
                    .collect(),
                _ => Vec::new(),
            };
            let mut identity = Vec::new();
            if let Some(command) = own("command") {
                identity.push(("command".to_owned(), command.clone()));
            }
            identity.push((
                "args".to_owned(),
                match own("args") {
                    Some(args @ Js::Arr(_)) => args.clone(),
                    _ => Js::Arr(Vec::new()),
                },
            ));
            identity.push(("env".to_owned(), Js::Obj(env)));
            Js::Obj(identity)
        }
    };
    crate::webhooks::seal::hex(&Sha256::digest(identity.stringify(false).as_bytes()))
}

impl Catalog {
    pub fn read(dir: &Path) -> Result<Self, String> {
        let Some(parsed) = read_json(&dir.join(CATALOG_FILE))? else {
            return Ok(Self::default());
        };
        let Some(root) = record_entries(Some(&parsed)) else {
            return Ok(Self::default());
        };
        if !matches!(zod::own(root, "v"), Some(Js::Num(v)) if *v == 1.0) {
            return Ok(Self::default());
        }
        let Some(servers) = record_entries(zod::own(root, "servers")) else {
            return Ok(Self::default());
        };
        Ok(Self {
            entries: zod::keys(servers)
                .into_iter()
                .filter_map(|name| {
                    let entry = zod::own(servers, name)?;
                    is_entry(entry).then(|| (name.to_owned(), entry.clone()))
                })
                .collect(),
        })
    }

    /// `hasApps(name)`: what the catalog learned of this configuration, if it learned anything.
    pub fn has_apps(&self, name: &str, raw: &Js) -> Option<bool> {
        let entry = record_entries(
            self.entries
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, entry)| entry),
        )?;
        if zod::own(entry, "hash").and_then(Js::as_str) != Some(config_hash(raw).as_str()) {
            return None;
        }
        match zod::own(entry, "apps") {
            Some(Js::Bool(apps)) => Some(*apps),
            _ => None,
        }
    }

    /// `forget(name)`: the catalog without the server, or none when it did not hold it (nothing is written).
    pub fn without(&self, name: &str) -> Option<Self> {
        self.entries
            .iter()
            .any(|(key, _)| key == name)
            .then(|| Self {
                entries: self
                    .entries
                    .iter()
                    .filter(|(key, _)| key != name)
                    .cloned()
                    .collect(),
            })
    }

    /// `save()`: `JSON.stringify({ v: 1, servers }, null, 2)` through a temporary file; a failed save is
    /// logged and the change goes on.
    pub fn save(&self, dir: &Path) {
        let text = Js::Obj(vec![
            ("v".to_owned(), Js::Num(1.0)),
            ("servers".to_owned(), Js::Obj(self.entries.clone())),
        ])
        .stringify(true);
        let path = dir.join(CATALOG_FILE);
        let Ok(suffix) = crate::webhooks::seal::random_bytes::<6>() else {
            return;
        };
        let temp = dir.join(format!(
            "{CATALOG_FILE}.{}.tmp",
            crate::webhooks::seal::hex(&suffix)
        ));
        let written = (|| -> std::io::Result<()> {
            use std::io::Write as _;
            std::fs::create_dir_all(dir)?;
            let mut options = std::fs::OpenOptions::new();
            options.create(true).truncate(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(&temp)?.write_all(text.as_bytes())?;
            std::fs::rename(&temp, &path)
        })();
        if let Err(error) = written {
            let _ = std::fs::remove_file(&temp);
            eprintln!("mcp apps: could not save the app catalog {error}");
        }
    }
}

/// A state `delete state[name]` may throw on (`null`, or the `length` of a list or a text).
const NOT_AN_OBJECT: &str = "an mcp-health.json that is not an object";

/// `mcp-health.json` as the original's checks hold it in memory.
#[derive(Debug, Clone)]
pub enum Health {
    Read(Js),
    /// A file this port does not read as JSON.parse does.
    Unported(String),
}

impl Health {
    /// `state` at start: the file, or `{}` when there is none or it does not parse.
    pub fn open(dir: &Path) -> Self {
        match read_json(&dir.join(HEALTH_FILE)) {
            Ok(Some(state)) => Health::Read(state),
            Ok(None) => Health::Read(Js::Obj(Vec::new())),
            Err(reason) => Health::Unported(reason),
        }
    }

    /// Whether a check of `name` that failed is held: who the server is off for is then worked out from
    /// what its command line names, which this port does not do.
    pub fn failed_check_held(&self, name: &str) -> Result<bool, String> {
        let state = match self {
            Health::Unported(reason) => return Err(reason.clone()),
            Health::Read(state) => state,
        };
        let Js::Obj(servers) = state else {
            return Ok(false);
        };
        let Some(Js::Obj(health)) = zod::own(servers, name) else {
            return Ok(false);
        };
        let Some(Js::Obj(checks)) = zod::own(health, "checks") else {
            return Ok(false);
        };
        Ok(checks.iter().any(|(_, check)| match check {
            Js::Obj(fields) => matches!(zod::own(fields, "ok"), Some(Js::Bool(false))),
            _ => false,
        }))
    }

    /// `changed(name)`: the state with the server's checks forgotten. `Err` where the original's `delete`
    /// could throw or its state is not read here.
    pub fn changed(&self, name: &str) -> Result<Health, String> {
        match self {
            Health::Unported(reason) => Err(reason.clone()),
            Health::Read(Js::Obj(entries)) => Ok(Health::Read(Js::Obj(
                entries
                    .iter()
                    .filter(|(key, _)| key != name)
                    .cloned()
                    .collect(),
            ))),
            Health::Read(_) => Err(NOT_AN_OBJECT.to_owned()),
        }
    }

    /// `save()`: `JSON.stringify(state)`, mode 0600; a failed save is logged and the change goes on.
    pub fn save(&self, dir: &Path) {
        if let Health::Read(state) = self {
            let written = std::fs::create_dir_all(dir)
                .map_err(|error| error.to_string())
                .and_then(|()| {
                    crate::store::write_atomic(&dir.join(HEALTH_FILE), &state.stringify(false))
                });
            if let Err(error) = written {
                eprintln!("[mcp] could not save server checks: {error}");
            }
        }
    }
}

/// `value` as `JSON.parse` of its text would give it.
pub fn js_of(value: &Value) -> Js {
    match value {
        Value::Null => Js::Null,
        Value::Bool(flag) => Js::Bool(*flag),
        Value::Number(n) => Js::Num(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(text) => Js::Str(text.clone()),
        Value::Array(items) => Js::Arr(items.iter().map(js_of).collect()),
        Value::Object(map) => Js::Obj(
            map.iter()
                .map(|(key, value)| (key.clone(), js_of(value)))
                .collect(),
        ),
    }
}
