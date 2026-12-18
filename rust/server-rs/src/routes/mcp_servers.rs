//! Custom MCP servers, the Postiz card, the X card and a team's own connections (feature F23):
//! - `GET /api/mcp/servers`, `POST /api/mcp/servers`, `POST /api/mcp/servers/import`,
//!   `PUT|PATCH|DELETE /api/mcp/servers/{name}`, `POST /api/mcp/servers/{name}/test` and
//!   `/api/mcp/servers/{name}/{sign-in|sign-out}[/{flow}]`, any method
//!   (`server/routes/mcp-servers.ts`, `server/host/mcp-config.ts`)
//! - `GET /api/bots/{id}/mcp-servers`, `GET /api/bots/{id}/tool-budget`
//! - `/api/postiz` and `/api/postiz/…` (`server/routes/postiz.ts`, `server/postiz/service.ts`)
//! - `GET /api/x/status` (`server/routes/x-connector.ts`)
//! - `/api/team/connection-scopes` and `/api/team/my-connections[/…]`
//!   (`server/routes/team-connections.ts`): a personal server has no team, so each is refused.
//!
//! On a personal server nobody's own connection is kept apart (`personMcp()` is empty), no
//! organisation's policy applies, whoever changes servers owns every Vault item, and a server added
//! from this computer runs here (`lentMcp.place` leaves it as it is).
//!
//! Not ported (each answered 501, never some other way):
//! - anything that reaches an MCP server or its sign-in provider: Test, starting a sign-in, signing
//!   out of a sign-in whose provider takes tokens back, the Postiz key check and recheck, and a change
//!   that leaves a URL server on for the app catalog's look at its tools (`serverChanged`);
//! - a change that has a command server's start checked again while bots that may start it exist
//!   (the check starts the server);
//! - who a command server whose start check failed is off for, a Vault key read from a linked
//!   password manager, a team's per-person connections on disk, and what [`crate::mcp`] and
//!   [`crate::vault`] name as not ported;
//! - the X card with the plan's included X research (it asks the relay for this month's calls);
//! - paired sessions on the routes that change servers, sign in, test, or show the Postiz card.
//!
//! `GET /api/bots/{id}/tool-budget` answers `null`: a budget is noted by the OpenAI-compatible chat
//! engine's turns, and this port runs none of them.

use std::cell::OnceCell;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock, TryLockError};

use serde_json::{Value, json};

use crate::js::{stringify_raw, trim, utf16_len};
use crate::mcp::postiz::{self, Entry, StatusOf, UserError};
use crate::mcp::registry::{self, Refused, Server, Transport};
use crate::mcp::stores::{Catalog, Health, OAuthStore, js_of};
use crate::memory_upkeep::json::Js;
use crate::turn::App;
use crate::vault::{self, KeyRead, KeysWrite, Vault};
use crate::zod;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer, refuse};

/// `MCP_CONFIG_BUSY`.
const MCP_BUSY: &str = "MCP servers are already being updated.";
const NOT_JSON: &str = "content-type must be application/json";
const SIGN_IN_GONE: &str = "This sign-in is no longer available in this browser. Start again.";
const URL_ONLY: &str = "Only servers reached by URL can be signed in to.";
const NAME_TAKEN: &str = "An MCP server with that name already exists.";
const PATCH_ONLY: &str = "Only an enabled or apps boolean can be changed here.";
const PASTE_FIRST: &str = "Paste the JSON block first.";
const NO_TEAM: &str = "Only a team's Cloud has connections for each person.";
const POSTIZ_BUSY: UserError = UserError {
    key: "serverError.postiz.mcpUpdating",
    text: "MCP servers are being updated. Try again in a moment.",
};
/// `readBody(req, 20_480)` of a pasted sign-in callback.
const CALLBACK_BODY_LIMIT_BYTES: usize = 20_480;
/// `readBody(req, 8_192)` of the Postiz key check.
const POSTIZ_KEY_BODY_LIMIT_BYTES: usize = 8_192;
/// `readBody(req)`.
const BODY_LIMIT_BYTES: usize = 1_000_000;
/// `MCP_OAUTH_CALLBACK_PATH`.
const CALLBACK_PATH: &str = "/mcp-oauth/callback";
/// `PEOPLE_CONNECTIONS_DIR` and `SCOPES_FILE` (`server/team-connections.ts`).
const PEOPLE_FILES: [&str; 2] = ["people-connections", "team-connection-scopes.json"];

const NAME: Seg = Seg::Any(4096);
const ANY: Seg = Seg::Any(4096);

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/mcp/servers",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("mcp"), Seg::Lit("servers")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.mcp_servers_list()),
    },
    RouteSpec {
        label: "POST /api/mcp/servers",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("mcp"), Seg::Lit("servers")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.mcp_server_add(&req)),
    },
    RouteSpec {
        label: "POST /api/mcp/servers/import",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("mcp"), Seg::Lit("servers"), Seg::Lit("import")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.mcp_servers_import(&req)),
    },
    RouteSpec {
        label: "POST /api/mcp/servers/{name}/test",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("mcp"),
            Seg::Lit("servers"),
            NAME,
            Seg::Lit("test"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| app.mcp_server_test(&req, params[0])),
    },
    RouteSpec {
        label: "ANY /api/mcp/servers/{name}/{action}",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("mcp"), Seg::Lit("servers"), NAME, ANY]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.mcp_sign_in(&req, params[0], params[1], None)
        }),
    },
    RouteSpec {
        label: "ANY /api/mcp/servers/{name}/{action}/{flow}",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("mcp"), Seg::Lit("servers"), NAME, ANY, ANY]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.mcp_sign_in(&req, params[0], params[1], Some(params[2]))
        }),
    },
    RouteSpec {
        label: "ANY /api/mcp/servers/{name}",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("mcp"), Seg::Lit("servers"), NAME]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| app.mcp_server_change(&req, params[0])),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/tool-budget",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("tool-budget")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, params| app.bot_tool_budget(params[0])),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/mcp-servers",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("mcp-servers")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, params| app.bot_mcp_servers(params[0])),
    },
    RouteSpec {
        label: "ANY /api/postiz",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("postiz")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.postiz_route(&req)),
    },
    RouteSpec {
        label: "ANY /api/postiz/*",
        method: None,
        pattern: RoutePattern::Prefix("/api/postiz/"),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.postiz_route(&req)),
    },
    RouteSpec {
        label: "ANY /api/x/status",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("x"), Seg::Lit("status")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.x_status(&req)),
    },
    RouteSpec {
        label: "ANY /api/team/connection-scopes",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("team"), Seg::Lit("connection-scopes")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| refuse(404, NO_TEAM)),
    },
    RouteSpec {
        label: "ANY /api/team/my-connections",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("team"), Seg::Lit("my-connections")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| refuse(404, NO_TEAM)),
    },
    RouteSpec {
        label: "ANY /api/team/my-connections/*",
        method: None,
        pattern: RoutePattern::Prefix("/api/team/my-connections/"),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| refuse(404, NO_TEAM)),
    },
];

/// `GET`, `POST` or any `/mcp-oauth/callback` (`server/index.ts:12444`), answered before any sign-in
/// is asked for: this port starts no sign-in, so no callback can be one it waits for
/// (`publicCallback`).
pub fn oauth_callback_answer() -> (u16, [(&'static str, &'static str); 3], &'static str) {
    (
        400,
        [
            ("content-type", "text/plain; charset=utf-8"),
            ("cache-control", "no-store"),
            ("referrer-policy", "no-referrer"),
        ],
        "Invalid sign-in callback. Return to OpenMausBot and try again.",
    )
}

/// Whether `path` is `MCP_OAUTH_CALLBACK_PATH`.
pub fn is_oauth_callback(path: &str) -> bool {
    path == CALLBACK_PATH
}

/// The one flag every writer of `cfg.mcpServers` takes (`mcpConfigBusy`).
fn busy_flag() -> &'static Mutex<()> {
    static FLAG: OnceLock<Mutex<()>> = OnceLock::new();
    FLAG.get_or_init(|| Mutex::new(()))
}

/// The flag held, or `None` while another writer holds it.
pub(super) fn hold() -> Option<MutexGuard<'static, ()>> {
    match busy_flag().try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

pub(super) fn no_route(req: &Incoming<'_>) -> Answer {
    refuse(404, &format!("no route: {} {}", req.method, req.path))
}

fn with_headers(status: u16, body: &Value, no_store: bool) -> Answer {
    let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    if no_store {
        headers.insert(0, ("cache-control".to_owned(), "no-store".to_owned()));
    }
    Answer::Bytes {
        status,
        headers,
        body: stringify_raw(body).into_bytes(),
    }
}

pub(super) fn no_store(status: u16, body: &Value) -> Answer {
    with_headers(status, body, true)
}

fn js_answer(status: u16, body: &Js) -> Answer {
    Answer::Json(status, body.stringify(false))
}

fn user_error(error: UserError) -> Value {
    json!({ "error": error.text, "errorKey": error.key })
}

/// `String(req.headers["content-type"] ?? "").toLowerCase().startsWith("application/json")`.
pub(super) fn sends_json(req: &Incoming<'_>) -> bool {
    req.content_type
        .as_deref()
        .unwrap_or("")
        .to_lowercase()
        .starts_with("application/json")
}

/// `readBody(req, limit)` read as `JSON.parse` reads it, keys in its order.
pub(super) fn read_js_body(req: &Incoming<'_>, limit: usize) -> Result<Js, Answer> {
    if req.body_slice().exceeds(limit) {
        return Err(refuse(413, "body too large"));
    }
    let text = String::from_utf8_lossy(req.body);
    if text.is_empty() {
        return Ok(Js::Obj(Vec::new()));
    }
    match registry::parse_text(&text) {
        Ok(Some(body)) => Ok(body),
        Ok(None) => Err(refuse(400, "invalid JSON body")),
        Err(reason) => Err(Answer::NotPorted(reason)),
    }
}

/// `body?.[key]` of a request body.
pub(super) fn field<'a>(body: &'a Js, key: &str) -> Option<&'a Js> {
    match body {
        Js::Obj(entries) => zod::own(entries, key),
        _ => None,
    }
}

fn refused(refusal: Refused) -> Answer {
    match refusal {
        Refused::Says(error) => refuse(400, &error),
        Refused::NotPorted(reason) => Answer::NotPorted(reason),
    }
}

/// `vaultKeysOf(body, ownsVault)` on a personal server: the Vault item ids of `vaultKeys`, when a list.
fn vault_keys_of(body: &Js) -> Option<Vec<String>> {
    match field(body, "vaultKeys") {
        Some(Js::Arr(items)) => Some(
            items
                .iter()
                .filter_map(|item| item.as_str().filter(|id| vault::is_item_id(id)))
                .map(str::to_owned)
                .collect(),
        ),
        _ => None,
    }
}

/// `mcpOAuthRedirectUri(url)`: a loopback port picked from the address (FNV-1a of its characters).
fn redirect_uri(url: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for ch in url.chars() {
        let mut units = [0u16; 2];
        hash ^= u32::from(ch.encode_utf16(&mut units)[0]);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("http://127.0.0.1:{}{CALLBACK_PATH}", 20_000 + hash % 20_000)
}

/// The Vault items `text` points at (`(?<![\w-])vault:(<id>)`), in order.
fn pointers(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find("vault:") {
        let start = from + at;
        let free = text[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'));
        match vault::item_at(&text[start + 6..]).filter(|_| free) {
            Some(item) => {
                out.push(item);
                from = start + 6 + item.len();
            }
            None => from = start + 1,
        }
    }
    out
}

/// The texts `keys.resolve` swaps pointers in, in its order, and whether each must stay one line.
fn keyed_texts(server: &Server) -> (Vec<&str>, bool) {
    match &server.transport {
        Transport::Remote { headers, oauth, .. } => {
            let mut texts: Vec<&str> = headers.iter().map(|(_, value)| value.as_str()).collect();
            if let Some(secret) = oauth
                .as_ref()
                .and_then(|oauth| oauth.client_secret.as_deref())
                .filter(|secret| !secret.is_empty())
            {
                texts.push(secret);
            }
            (texts, true)
        }
        Transport::Stdio { env, .. } => {
            (env.iter().map(|(_, value)| value.as_str()).collect(), false)
        }
    }
}

fn holds_pointer(server: &Server) -> bool {
    keyed_texts(server)
        .0
        .iter()
        .any(|text| !pointers(text).is_empty())
}

/// The stores one request reads beside `config.json`, each read once.
struct Stores<'a> {
    dir: &'a Path,
    oauth: OAuthStore,
    catalog: Catalog,
    health: Health,
    vault: OnceCell<Result<Vault, String>>,
}

impl<'a> Stores<'a> {
    fn read(dir: &'a Path) -> Result<Self, String> {
        Ok(Self {
            dir,
            oauth: OAuthStore::read(dir)?,
            catalog: Catalog::read(dir)?,
            health: Health::open(dir),
            vault: OnceCell::new(),
        })
    }

    fn vault(&self) -> Result<&Vault, String> {
        self.vault
            .get_or_init(|| Vault::read(self.dir))
            .as_ref()
            .map_err(Clone::clone)
    }

    /// `keys.resolve(name, server)` for the person: `Ok(true)` when every key reads, `Ok(false)` when
    /// the first that does not is gone (`removed`).
    fn keys_read(&self, name: &str, server: &Server) -> Result<bool, String> {
        if !holds_pointer(server) {
            return Ok(true);
        }
        let vault = self.vault()?;
        let (texts, one_line) = keyed_texts(server);
        for text in texts {
            for item in pointers(text) {
                match vault.key(name, item)? {
                    KeyRead::Removed => return Ok(false),
                    KeyRead::Linked => {
                        return Err("a Vault key read from a linked password manager".to_owned());
                    }
                    KeyRead::Value(value) if one_line && value.contains(['\r', '\n']) => {
                        return Ok(false);
                    }
                    KeyRead::Value(_) => {}
                }
            }
        }
        Ok(true)
    }

    /// `mcpServerResponse()` with `withServerDetails`: each server that parses as the settings list
    /// shows it, its sign-in's state, and whether it has apps.
    fn listing(&self, servers: &[(String, Js)]) -> Result<Vec<Js>, String> {
        let mut out = Vec::new();
        for (name, server) in registry::list(servers) {
            let mut fields = server.listing(&name);
            if let Some(url) = server.url() {
                if let Transport::Remote { oauth: Some(_), .. } = &server.transport
                    && let Some((_, Js::Obj(client))) =
                        fields.iter_mut().find(|(key, _)| key == "oauth")
                {
                    client.push(("redirectUri".to_owned(), Js::string(&redirect_uri(url))));
                }
                let auth = self.oauth.auth_state(&name, url);
                if auth != "none" {
                    fields.push(("auth".to_owned(), Js::string(auth)));
                }
            }
            if !server.remote() && server.enabled && self.health.failed_check_held(&name)? {
                return Err(format!(
                    "who the command server {name}, whose start check failed, is off for (the bots that start it)"
                ));
            }
            if !self.keys_read(&name, &server)? {
                fields.push(("keyOff".to_owned(), Js::Bool(true)));
            }
            fields.push(("scope".to_owned(), Js::string("team")));
            let raw = zod::own(servers, &name).ok_or("a listed server that is not there")?;
            if let Some(apps) = self.catalog.has_apps(&name, raw) {
                fields.push(("hasApps".to_owned(), Js::Bool(apps)));
            }
            out.push(Js::Obj(fields));
        }
        Ok(out)
    }

    /// Whether `serverChanged(name)` looks at this URL server's tools over the network.
    fn catalog_probes(&self, name: &str, server: &Server) -> Result<bool, String> {
        let Some(url) = server.url() else {
            return Ok(false);
        };
        if !server.enabled || server.apps_off || server.runs_on.is_some() {
            return Ok(false);
        }
        if self.oauth.auth_state(name, url) == "needs-sign-in" {
            return Ok(false);
        }
        self.keys_read(name, server)
    }
}

/// `{ servers }` as an answer body.
fn servers_body(list: Vec<Js>, added: Option<&[String]>) -> Js {
    let mut out = vec![("servers".to_owned(), Js::Arr(list))];
    if let Some(added) = added {
        out.push((
            "added".to_owned(),
            Js::Arr(added.iter().map(|name| Js::string(name)).collect()),
        ));
    }
    Js::Obj(out)
}

/// A team's per-person connections and scopes on disk: forgetting a server there is not ported.
fn people_kept(dir: &Path) -> Option<String> {
    PEOPLE_FILES
        .iter()
        .find(|file| dir.join(file).symlink_metadata().is_ok())
        .map(|file| format!("forgetting a server in a team's per-person connections ({file})"))
}

/// The record with `name` set to `value`: in its place when there, else last.
fn with_entry(servers: &[(String, Js)], name: &str, value: Js) -> Vec<(String, Js)> {
    let mut next = servers.to_vec();
    match next.iter_mut().find(|(key, _)| key == name) {
        Some((_, slot)) => *slot = value,
        None => next.push((name.to_owned(), value)),
    }
    next
}

fn without_entry(servers: &[(String, Js)], name: &str) -> Vec<(String, Js)> {
    servers
        .iter()
        .filter(|(key, _)| key != name)
        .cloned()
        .collect()
}

/// The record and the entry `stored(name)` found, or its refusal.
type Stored = Result<(Vec<(String, Js)>, Server), Answer>;

/// What the Postiz card reads: Postiz Cloud's address, the saved key and address, and the `postiz`
/// entry.
struct PostizPlace {
    cloud: String,
    key: String,
    url_setting: Option<String>,
    entry: Entry,
}

/// What a change writes beside `config.json`, planned before anything is written.
#[derive(Default)]
struct Writes {
    vault: Option<(Vault, KeysWrite)>,
    catalog: Option<Catalog>,
    health: Option<Health>,
    oauth: Option<OAuthStore>,
}

impl App {
    /// `cfg.mcpServers` as `config.json` holds it.
    pub(super) fn mcp_servers_raw(&self) -> Result<Vec<(String, Js)>, String> {
        let file = crate::voice::read_config_file(self.data_dir())?;
        let Some(disk) = file.disk else {
            return if file.missing {
                Ok(Vec::new())
            } else {
                Err("a config.json that is not a settings file".to_owned())
            };
        };
        match disk.get("mcpServers") {
            None => Ok(Vec::new()),
            Some(Value::Object(servers)) => Ok(servers
                .iter()
                .map(|(name, value)| (name.clone(), js_of(value)))
                .collect()),
            Some(_) => Err("a config.json whose mcpServers is not an object".to_owned()),
        }
    }

    fn mcp_listing_now(&self) -> Result<Vec<Js>, String> {
        let servers = self.mcp_servers_raw()?;
        Stores::read(self.data_dir())?.listing(&servers)
    }

    pub(super) fn mcp_servers_list(&self) -> Answer {
        match self.mcp_listing_now() {
            Ok(list) => js_answer(200, &servers_body(list, None)),
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    /// Whether bots that may start a command server exist: its start check would start it.
    fn starts_checked(
        &self,
        stores: &Stores<'_>,
        name: &str,
        server: &Server,
    ) -> Result<bool, String> {
        if server.remote() || !server.enabled || !stores.keys_read(name, server)? {
            return Ok(false);
        }
        Ok(!self.store().bots.is_empty())
    }

    /// Writes `next` and what `writes` plans, in the original's order, and announces the change.
    fn mcp_commit(&self, next: Option<&[(String, Js)]>, writes: Writes) -> Result<(), String> {
        let dir = self.data_dir();
        if let Some((vault, write)) = &writes.vault {
            vault.save(dir, write)?;
        }
        if let Some(next) = next {
            crate::usage_caps::save_config_key(
                dir,
                "mcpServers",
                Js::Obj(next.to_vec()).to_value(),
            )?;
        }
        if let Some(catalog) = &writes.catalog {
            catalog.save(dir);
        }
        if let Some(health) = &writes.health {
            health.save(dir);
        }
        if let Some(oauth) = &writes.oauth {
            oauth.save(dir)?;
        }
        Ok(())
    }

    /// `mcpServersHost.keyChanged(item)` once the Vault reads as `vault`: each server given the item's
    /// key has its start checks forgotten (`health.changed`). `Ok(None)`: no server has the key.
    pub(super) fn mcp_key_changed(
        &self,
        vault: &Vault,
        item: &str,
    ) -> Result<Option<Health>, String> {
        let names = vault.servers_using_key(item);
        if names.is_empty() {
            return Ok(None);
        }
        let stores = Stores::read(self.data_dir())?;
        let _ = stores.vault.set(Ok(vault.clone()));
        let servers = self.mcp_servers_raw()?;
        let listed = registry::list(&servers);
        let mut health = stores.health.clone();
        for name in &names {
            health = health.changed(name)?;
            if let Some((_, server)) = listed.iter().find(|(listed, _)| listed == name)
                && self.starts_checked(&stores, name, server)?
            {
                return Err(format!(
                    "a Vault change to a key the enabled command server {name} reads, whose start check then starts it"
                ));
            }
        }
        Ok(Some(health))
    }

    pub(super) fn announce_mcp(&self) {
        self.store().broadcast(json!({ "kind": "mcp.changed" }));
    }

    pub(super) fn mcp_server_add(&self, req: &Incoming<'_>) -> Answer {
        if !sends_json(req) {
            return refuse(415, NOT_JSON);
        }
        let body = match read_js_body(req, BODY_LIMIT_BYTES) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let name = match field(&body, "name") {
            Some(Js::Str(name)) => name.clone(),
            _ => String::new(),
        };
        let server = match registry::parse_mutation(&name, &registry::server_body(&body), None) {
            Ok(server) => server,
            Err(refusal) => return refused(refusal),
        };
        let keys = vault_keys_of(&body);
        let Some(_held) = hold() else {
            return refuse(409, MCP_BUSY);
        };
        match self.mcp_add_held(&name, &server, keys.as_deref()) {
            Ok(answer) => answer,
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    fn mcp_add_held(
        &self,
        name: &str,
        server: &Server,
        keys: Option<&[String]>,
    ) -> Result<Answer, String> {
        let current = self.mcp_servers_raw()?;
        if zod::own(&current, name).is_some() {
            return Ok(refuse(409, NAME_TAKEN));
        }
        if let Some(limit) = registry::limit_error(
            current.iter().map(|(_, value)| value),
            &[server.bot.as_deref()],
        ) {
            return Ok(refuse(400, &limit));
        }
        let dir = self.data_dir();
        let stores = Stores::read(dir)?;
        let mut writes = Writes::default();
        if let Some(keys) = keys
            && let Some(write) = stores.vault()?.granted(name, keys)?
        {
            writes.vault = Some((stores.vault()?.after(&write), write));
        }
        let next = with_entry(&current, name, server.to_js());
        // Added servers are off, so neither the app catalog nor a start check reaches them.
        writes.health = Some(stores.health.changed(name)?);
        let list = self.planned(&stores, &writes).listing(&next)?;
        self.mcp_commit(Some(&next), writes)?;
        self.announce_mcp();
        Ok(js_answer(201, &servers_body(list, None)))
    }

    pub(super) fn mcp_servers_import(&self, req: &Incoming<'_>) -> Answer {
        if !sends_json(req) {
            return refuse(415, NOT_JSON);
        }
        let Some(_held) = hold() else {
            return refuse(409, MCP_BUSY);
        };
        let body = match read_js_body(req, BODY_LIMIT_BYTES) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let text = match field(&body, "json") {
            Some(Js::Str(text)) => text.as_str(),
            _ => "",
        };
        if trim(text).is_empty() {
            return refuse(400, PASTE_FIRST);
        }
        let servers = match registry::parse_import(text) {
            Ok(servers) => servers,
            Err(refusal) => return refused(refusal),
        };
        match self.mcp_import_held(&servers) {
            Ok(answer) => answer,
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    fn mcp_import_held(&self, servers: &[(String, Server)]) -> Result<Answer, String> {
        let current = self.mcp_servers_raw()?;
        let taken: Vec<&str> = servers
            .iter()
            .map(|(name, _)| name.as_str())
            .filter(|name| zod::own(&current, name).is_some())
            .collect();
        if !taken.is_empty() {
            return Ok(refuse(
                409,
                &format!(
                    "Already added: {}. Remove or rename {} first.",
                    taken.join(", "),
                    if taken.len() == 1 { "it" } else { "them" }
                ),
            ));
        }
        let bots: Vec<Option<&str>> = servers
            .iter()
            .map(|(_, server)| server.bot.as_deref())
            .collect();
        if let Some(limit) = registry::limit_error(current.iter().map(|(_, value)| value), &bots) {
            return Ok(refuse(400, &limit));
        }
        let mut next = current.clone();
        for (name, server) in servers {
            next = with_entry(&next, name, server.to_js());
        }
        let list = Stores::read(self.data_dir())?.listing(&next)?;
        self.mcp_commit(Some(&next), Writes::default())?;
        self.announce_mcp();
        let added: Vec<String> = servers.iter().map(|(name, _)| name.clone()).collect();
        Ok(js_answer(201, &servers_body(list, Some(&added))))
    }

    pub(super) fn mcp_server_test(&self, req: &Incoming<'_>, name: &str) -> Answer {
        if !registry::is_mcp_name(name) {
            return no_route(req);
        }
        let servers = match self.mcp_servers_raw() {
            Ok(servers) => servers,
            Err(reason) => return Answer::NotPorted(reason),
        };
        let Some(raw) = zod::own(&servers, name) else {
            if registry::INHERITED_NAMES.contains(&name) {
                return Answer::NotPorted(format!(
                    "a server named {name}, which every JavaScript object inherits"
                ));
            }
            return refuse(404, &registry::not_found(name));
        };
        match registry::parse_stored(name, raw) {
            Err(refusal) => refused(refusal),
            Ok(server) if server.runs_on.is_some() => Answer::NotPorted(
                "testing a server that runs on another computer (through lending)".to_owned(),
            ),
            Ok(_) => {
                Answer::NotPorted("testing an MCP server, which starts or calls it".to_owned())
            }
        }
    }

    pub(super) fn mcp_sign_in(
        &self,
        req: &Incoming<'_>,
        name: &str,
        action: &str,
        flow: Option<&str>,
    ) -> Answer {
        let flow_ok = flow.is_none_or(|flow| {
            flow.len() == 36
                && flow
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
        });
        if !registry::is_mcp_name(name) || !matches!(action, "sign-in" | "sign-out") || !flow_ok {
            return no_route(req);
        }
        let servers = match self.mcp_servers_raw() {
            Ok(servers) => servers,
            Err(reason) => return Answer::NotPorted(reason),
        };
        let server = match zod::own(&servers, name) {
            None if registry::INHERITED_NAMES.contains(&name) => {
                return Answer::NotPorted(format!(
                    "a server named {name}, which every JavaScript object inherits"
                ));
            }
            None => None,
            Some(raw) => match registry::parse_stored(name, raw) {
                Ok(server) => Some(server),
                Err(Refused::Says(_)) => None,
                Err(Refused::NotPorted(reason)) => return Answer::NotPorted(reason),
            },
        };
        let Some(server) = server else {
            return refuse(404, &registry::not_found(name));
        };
        let Some(url) = server.url() else {
            return refuse(400, URL_ONLY);
        };
        if let Some(runs_on) = &server.runs_on {
            return refuse(
                409,
                &format!(
                    "This server runs on {}, so it isn't started here.",
                    runs_on.label
                ),
            );
        }
        match (action, req.method, flow) {
            ("sign-out", "POST", None) => self.mcp_sign_out(name, url),
            ("sign-in", "GET", Some(_)) | ("sign-in", "DELETE", _) => {
                no_store(404, &json!({ "error": SIGN_IN_GONE }))
            }
            ("sign-in", "POST", Some(_)) => {
                if !sends_json(req) {
                    return no_store(415, &json!({ "error": NOT_JSON }));
                }
                let body = match read_js_body(req, CALLBACK_BODY_LIMIT_BYTES) {
                    Ok(body) => body,
                    Err(Answer::Json(status, text)) => {
                        return Answer::Bytes {
                            status,
                            headers: vec![
                                ("cache-control".to_owned(), "no-store".to_owned()),
                                ("content-type".to_owned(), "application/json".to_owned()),
                            ],
                            body: text.into_bytes(),
                        };
                    }
                    Err(answer) => return answer,
                };
                if !matches!(field(&body, "callbackUrl"), Some(Js::Str(_))) {
                    return no_store(
                        400,
                        &json!({ "error": "A complete callbackUrl is required." }),
                    );
                }
                no_store(404, &json!({ "error": SIGN_IN_GONE }))
            }
            ("sign-in", "POST", None) => Answer::NotPorted(
                "starting an MCP sign-in, which asks the server's sign-in provider".to_owned(),
            ),
            _ => no_store(405, &json!({ "error": "method not allowed" })),
        }
    }

    /// `mcpOAuth.signOut(name, url)`: the sign-in forgotten, and its token sent back to its provider
    /// when it takes tokens back (not ported).
    fn mcp_sign_out(&self, name: &str, url: &str) -> Answer {
        let result = (|| -> Result<Answer, String> {
            let dir = self.data_dir();
            let stores = Stores::read(dir)?;
            if stores.oauth.revokes(name, url) {
                return Err(
                    "signing out of a sign-in whose provider takes its token back".to_owned(),
                );
            }
            let servers = self.mcp_servers_raw()?;
            let writes = Writes {
                oauth: stores.oauth.without(name),
                ..Writes::default()
            };
            let list = self.planned(&stores, &writes).listing(&servers)?;
            self.mcp_commit(None, writes)?;
            Ok(js_answer(200, &servers_body(list, None)))
        })();
        result.unwrap_or_else(Answer::NotPorted)
    }

    pub(super) fn mcp_server_change(&self, req: &Incoming<'_>, name: &str) -> Answer {
        if !registry::is_mcp_name(name) || !matches!(req.method, "PUT" | "PATCH" | "DELETE") {
            return no_route(req);
        }
        if req.method != "DELETE" && !sends_json(req) {
            return refuse(415, NOT_JSON);
        }
        if req.method == "DELETE" {
            let Some(_held) = hold() else {
                return refuse(409, MCP_BUSY);
            };
            return self.mcp_remove_held(name).unwrap_or_else(Answer::NotPorted);
        }
        let body = match read_js_body(req, BODY_LIMIT_BYTES) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let current = match self.mcp_servers_raw() {
            Ok(current) => current,
            Err(reason) => return Answer::NotPorted(reason),
        };
        let Some(raw) = zod::own(&current, name) else {
            return refuse(404, &registry::not_found(name));
        };
        let existing = match registry::parse_stored(name, raw) {
            Ok(existing) => existing,
            Err(refusal) => return refused(refusal),
        };
        if req.method == "PATCH" {
            let change = match &body {
                Js::Obj(entries) => match zod::keys(entries).as_slice() {
                    [key @ ("enabled" | "apps")] => match zod::own(entries, key) {
                        Some(Js::Bool(on)) => Some((*key == "enabled", *on)),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            };
            let Some((enabled, on)) = change else {
                return refuse(400, PATCH_ONLY);
            };
            let Some(_held) = hold() else {
                return refuse(409, MCP_BUSY);
            };
            let result = if enabled {
                self.mcp_set_enabled_held(name, on)
            } else {
                self.mcp_set_apps_held(name, on)
            };
            return result.unwrap_or_else(Answer::NotPorted);
        }
        let fields = match &body {
            Js::Obj(entries) => Js::Obj(
                entries
                    .iter()
                    .filter(|(key, _)| key != "vaultKeys")
                    .cloned()
                    .collect(),
            ),
            Js::Null | Js::Undefined | Js::Bool(_) | Js::Num(_) => Js::Obj(Vec::new()),
            Js::Str(_) | Js::Arr(_) => {
                return Answer::NotPorted("a server's edit sent as a list or a text".to_owned());
            }
        };
        let server = match registry::parse_mutation(name, &fields, Some(&existing)) {
            Ok(server) => server,
            Err(refusal) => return refused(refusal),
        };
        let keys = vault_keys_of(&body);
        let Some(_held) = hold() else {
            return refuse(409, MCP_BUSY);
        };
        self.mcp_replace_held(name, &server, keys.as_deref())
            .unwrap_or_else(Answer::NotPorted)
    }

    /// `stored(name)`: the record and its entry as it parses, or the refusal.
    fn mcp_stored(&self, name: &str) -> Result<Stored, String> {
        let current = self.mcp_servers_raw()?;
        let Some(raw) = zod::own(&current, name) else {
            return Ok(Err(refuse(404, &registry::not_found(name))));
        };
        Ok(match registry::parse_stored(name, raw) {
            Ok(existing) => Ok((current, existing)),
            Err(Refused::Says(error)) => Err(refuse(400, &error)),
            Err(Refused::NotPorted(reason)) => return Err(reason),
        })
    }

    fn mcp_replace_held(
        &self,
        name: &str,
        server: &Server,
        keys: Option<&[String]>,
    ) -> Result<Answer, String> {
        let (current, existing) = match self.mcp_stored(name)? {
            Ok(found) => found,
            Err(answer) => return Ok(answer),
        };
        if server.bot != existing.bot {
            let others = without_entry(&current, name);
            if let Some(limit) = registry::limit_error(
                others.iter().map(|(_, value)| value),
                &[server.bot.as_deref()],
            ) {
                return Ok(refuse(400, &limit));
            }
        }
        let dir = self.data_dir();
        let stores = Stores::read(dir)?;
        let mut writes = Writes::default();
        if let Some(keys) = keys
            && let Some(write) = stores.vault()?.granted(name, keys)?
        {
            writes.vault = Some((stores.vault()?.after(&write), write));
        }
        let next = with_entry(&current, name, server.to_js());
        writes.catalog = stores.catalog.without(name);
        writes.health = Some(stores.health.changed(name)?);
        // A sign-in belongs to one address, and to one sign-in app with its scopes.
        let app = |entry: &Server| match &entry.transport {
            Transport::Remote {
                oauth: Some(oauth), ..
            } => Some((oauth.client_id.clone(), oauth.scopes.clone())),
            _ => None,
        };
        let before = existing.url();
        let after = server.url();
        if before != after
            || app(&existing) != app(server)
            || after.is_some_and(|url| stores.oauth.auth_state(name, url) == "needs-sign-in")
        {
            writes.oauth = stores.oauth.without(name);
        }
        let planned = self.planned(&stores, &writes);
        if planned.catalog_probes(name, server)? {
            return Err(
                "a change that leaves a URL server on, which the app catalog then looks at over the network"
                    .to_owned(),
            );
        }
        if self.starts_checked(&planned, name, server)? {
            return Err(
                "a change to an enabled command server, whose start check starts it for the bots that use it"
                    .to_owned(),
            );
        }
        let list = planned.listing(&next)?;
        self.mcp_commit(Some(&next), writes)?;
        self.announce_mcp();
        Ok(js_answer(200, &servers_body(list, None)))
    }

    /// The stores as they read once `writes` are made.
    fn planned<'a>(&self, stores: &Stores<'a>, writes: &Writes) -> Stores<'a> {
        let planned = Stores {
            dir: stores.dir,
            oauth: writes.oauth.clone().unwrap_or_else(|| stores.oauth.clone()),
            catalog: writes
                .catalog
                .clone()
                .unwrap_or_else(|| stores.catalog.clone()),
            health: writes
                .health
                .clone()
                .unwrap_or_else(|| stores.health.clone()),
            vault: OnceCell::new(),
        };
        if let Some((vault, _)) = &writes.vault {
            let _ = planned.vault.set(Ok(vault.clone()));
        } else if let Some(read) = stores.vault.get() {
            let _ = planned.vault.set(read.clone());
        }
        planned
    }

    fn mcp_set_enabled_held(&self, name: &str, enabled: bool) -> Result<Answer, String> {
        let (current, mut server) = match self.mcp_stored(name)? {
            Ok(found) => found,
            Err(answer) => return Ok(answer),
        };
        server.enabled = enabled;
        let next = with_entry(&current, name, server.to_js());
        let stores = Stores::read(self.data_dir())?;
        let writes = Writes {
            health: Some(stores.health.changed(name)?),
            ..Writes::default()
        };
        let planned = self.planned(&stores, &writes);
        if enabled && planned.catalog_probes(name, &server)? {
            return Err(
                "turning on a URL server, which the app catalog then looks at over the network"
                    .to_owned(),
            );
        }
        if self.starts_checked(&planned, name, &server)? {
            return Err(
                "turning on a command server, whose start check starts it for the bots that use it"
                    .to_owned(),
            );
        }
        let list = planned.listing(&next)?;
        self.mcp_commit(Some(&next), writes)?;
        self.announce_mcp();
        Ok(js_answer(200, &servers_body(list, None)))
    }

    fn mcp_set_apps_held(&self, name: &str, apps: bool) -> Result<Answer, String> {
        let (current, mut server) = match self.mcp_stored(name)? {
            Ok(found) => found,
            Err(answer) => return Ok(answer),
        };
        // `{ ...rest, ...(apps ? {} : { apps: false }) }`: `apps` leaves its place and comes last.
        let Js::Obj(mut entry) = server.to_js() else {
            return Err("a stored server that is not an object".to_owned());
        };
        entry.retain(|(key, _)| key != "apps");
        if !apps {
            entry.push(("apps".to_owned(), Js::Bool(false)));
        }
        server.apps_off = !apps;
        let next = with_entry(&current, name, Js::Obj(entry));
        let stores = Stores::read(self.data_dir())?;
        if apps && stores.catalog_probes(name, &server)? {
            return Err(
                "turning a URL server's apps on, which the app catalog then looks at over the network"
                    .to_owned(),
            );
        }
        let list = stores.listing(&next)?;
        self.mcp_commit(Some(&next), Writes::default())?;
        self.announce_mcp();
        Ok(js_answer(200, &servers_body(list, None)))
    }

    fn mcp_remove_held(&self, name: &str) -> Result<Answer, String> {
        let current = self.mcp_servers_raw()?;
        if zod::own(&current, name).is_none() {
            return Ok(refuse(404, &registry::not_found(name)));
        }
        let dir = self.data_dir();
        if let Some(reason) = people_kept(dir) {
            return Err(reason);
        }
        let next = without_entry(&current, name);
        let stores = Stores::read(dir)?;
        let mut writes = Writes::default();
        if let Some(write) = stores.vault()?.forgotten(name)? {
            writes.vault = Some((stores.vault()?.after(&write), write));
        }
        writes.oauth = stores.oauth.without(name);
        writes.catalog = stores.catalog.without(name);
        let list = self.planned(&stores, &writes).listing(&next)?;
        // `persistMcpServers`, then the keys, the sign-in and the catalog go.
        crate::usage_caps::save_config_key(dir, "mcpServers", Js::Obj(next).to_value())?;
        self.mcp_commit(None, writes)?;
        self.announce_mcp();
        Ok(js_answer(200, &servers_body(list, None)))
    }

    /// `store.bot(id)`: the bot's id and its server selection, when there is one.
    fn mcp_bot(&self, id: &str) -> Option<Option<Vec<String>>> {
        let store = self.store();
        let bot = store.bot(id)?;
        Some(match bot.get("mcpServers") {
            Some(Value::Array(names)) => Some(
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
            ),
            _ => None,
        })
    }

    pub(super) fn bot_tool_budget(&self, id: &str) -> Answer {
        if self.mcp_bot(id).is_none() {
            return json_answer(404, bot_missing());
        }
        json_answer(200, json!({ "budget": null }))
    }

    pub(super) fn bot_mcp_servers(&self, id: &str) -> Answer {
        let Some(selection) = self.mcp_bot(id) else {
            return json_answer(404, bot_missing());
        };
        let list = match self.mcp_listing_now() {
            Ok(list) => list,
            Err(reason) => return Answer::NotPorted(reason),
        };
        let mut out = Vec::new();
        for entry in &list {
            let Js::Obj(fields) = entry else { continue };
            let text = |key: &str| zod::own(fields, key).and_then(Js::as_str);
            if text("bot").is_some_and(|bot| !bot.is_empty() && bot != id) {
                continue;
            }
            let name = text("name").unwrap_or_default();
            let enabled = matches!(zod::own(fields, "enabled"), Some(Js::Bool(true)));
            let on = enabled
                && selection
                    .as_ref()
                    .is_none_or(|names| names.iter().any(|selected| selected == name));
            let mut row = vec![
                ("name".to_owned(), Js::string(name)),
                ("enabled".to_owned(), Js::Bool(enabled)),
                ("on".to_owned(), Js::Bool(on)),
            ];
            if let Some(Js::Arr(off_for)) = zod::own(fields, "offFor")
                && off_for.iter().any(|bot| bot.as_str() == Some(id))
            {
                row.push(("offFor".to_owned(), Js::Bool(true)));
            }
            out.push(Js::Obj(row));
        }
        js_answer(200, &Js::Obj(vec![("servers".to_owned(), Js::Arr(out))]))
    }

    pub(super) fn x_status(&self, req: &Incoming<'_>) -> Answer {
        if req.method != "GET" {
            return refuse(405, "Use GET.");
        }
        let env = self.app_config().env().clone();
        let set = |key: &str| env.get(key).is_some_and(|value| !trim(value).is_empty());
        if set("OMB_CLOUD_X_URL") && set("OMB_CLOUD_X_TOKEN") {
            return Answer::NotPorted(
                "the plan's included X research, whose relay is asked for this month's calls"
                    .to_owned(),
            );
        }
        let cfg = {
            let config = self.app_config();
            let voice = self.voice();
            config.load_effective_config(&voice)
        };
        let own = cfg
            .get("treg")
            .and_then(|treg| treg.get("key"))
            .and_then(Value::as_str)
            .is_some_and(|key| !trim(key).is_empty());
        no_store(
            200,
            &json!({ "using": if own { Value::from("own") } else { Value::Null }, "ownKey": own, "included": false }),
        )
    }

    pub(super) fn postiz_route(&self, req: &Incoming<'_>) -> Answer {
        if !req.is_admin {
            return json_answer(403, user_error(postiz::ADMIN_ONLY));
        }
        let sub = req.path.strip_prefix("/api/postiz").unwrap_or_default();
        let result = match (sub, req.method) {
            ("", "GET") => self.postiz_status().map(|status| no_store_js(200, &status)),
            ("", "DELETE") => self.postiz_disconnect(),
            ("", _) => Ok(no_store(405, &json!({ "error": "method not allowed" }))),
            (_, method) if method != "POST" => {
                Ok(no_store(405, &json!({ "error": "method not allowed" })))
            }
            ("/sign-in", _) => self.postiz_prepare_sign_in(),
            ("/check", _) => self.postiz_recheck(),
            ("/key-check", _) => self.postiz_key_check(req),
            _ => Ok(no_store(404, &json!({ "error": "not found" }))),
        };
        result.unwrap_or_else(Answer::NotPorted)
    }

    /// What the Postiz card reads: the cloud's address, the saved key and address, the `postiz` entry.
    fn postiz_place(&self) -> Result<PostizPlace, String> {
        let env = self.app_config().env().clone();
        let cloud = postiz::cloud(env.get("OMB_POSTIZ_CLOUD_URL").map(String::as_str));
        let cfg = {
            let config = self.app_config();
            let voice = self.voice();
            config.load_effective_config(&voice)
        };
        let setting = |key: &str| {
            cfg.get("postiz")
                .and_then(|postiz| postiz.get(key))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let key = trim(&setting("key").unwrap_or_default()).to_owned();
        let url_setting = setting("url");
        let servers = self.mcp_servers_raw()?;
        let entry = match zod::own(&servers, postiz::POSTIZ_SERVER) {
            None => Entry::None,
            Some(raw) => match registry::parse_stored(postiz::POSTIZ_SERVER, raw) {
                Ok(server) if server.remote() => Entry::Remote(Box::new(server)),
                Ok(_) | Err(Refused::Says(_)) => Entry::Other,
                Err(Refused::NotPorted(reason)) => return Err(reason),
            },
        };
        Ok(PostizPlace {
            cloud,
            key,
            url_setting,
            entry,
        })
    }

    fn postiz_status(&self) -> Result<Js, String> {
        let PostizPlace {
            cloud,
            key,
            url_setting,
            entry,
        } = self.postiz_place()?;
        let oauth = OAuthStore::read(self.data_dir())?;
        let auth = match &entry {
            Entry::Remote(server) => {
                oauth.auth_state(postiz::POSTIZ_SERVER, server.url().unwrap_or_default())
            }
            _ => "none",
        };
        Ok(postiz::status(&StatusOf {
            cloud: &cloud,
            key: &key,
            url_setting: url_setting.as_deref(),
            entry: &entry,
            auth,
        }))
    }

    fn postiz_method(&self) -> Result<Option<&'static str>, String> {
        let PostizPlace {
            cloud,
            key,
            url_setting,
            entry,
        } = self.postiz_place()?;
        Ok(postiz::method(&StatusOf {
            cloud: &cloud,
            key: &key,
            url_setting: url_setting.as_deref(),
            entry: &entry,
            auth: "none",
        }))
    }

    /// `write(next)` of the Postiz card: the `postiz` entry set or removed, its sign-in forgotten when
    /// its address changes, and the catalog's entry for it gone.
    fn postiz_write(&self, next: Option<Js>, before_url: Option<&str>) -> Result<(), String> {
        let dir = self.data_dir();
        let servers = self.mcp_servers_raw()?;
        let next_url = next
            .as_ref()
            .and_then(|entry| field(entry, "url"))
            .and_then(Js::as_str)
            .map(str::to_owned);
        let record = match next {
            Some(entry) => with_entry(&servers, postiz::POSTIZ_SERVER, entry),
            None => without_entry(&servers, postiz::POSTIZ_SERVER),
        };
        let stores = Stores::read(dir)?;
        let writes = Writes {
            oauth: if next_url.is_none() || before_url != next_url.as_deref() {
                stores.oauth.without(postiz::POSTIZ_SERVER)
            } else {
                None
            },
            catalog: stores.catalog.without(postiz::POSTIZ_SERVER),
            ..Writes::default()
        };
        crate::usage_caps::save_config_key(dir, "mcpServers", Js::Obj(record).to_value())?;
        self.announce_mcp();
        self.mcp_commit(None, writes)
    }

    fn postiz_prepare_sign_in(&self) -> Result<Answer, String> {
        let Some(_held) = hold() else {
            return Ok(no_store(409, &postiz_refusal(POSTIZ_BUSY, "busy")));
        };
        if self.postiz_method()? == Some("taken") {
            return Ok(no_store(
                409,
                &json!({ "error": postiz::TAKEN, "code": "taken" }),
            ));
        }
        let PostizPlace {
            cloud,
            key: _,
            url_setting: _,
            entry,
        } = self.postiz_place()?;
        let url = postiz::sign_in_url(&cloud);
        let before = match &entry {
            Entry::Remote(server) => server.url().map(str::to_owned),
            _ => None,
        };
        if before.as_deref() != Some(url.as_str()) {
            // The entry is off, so the app catalog does not look at it.
            self.postiz_write(Some(postiz::card_entry(&url, false)), before.as_deref())?;
        }
        Ok(no_store_js(200, &self.postiz_status()?))
    }

    fn postiz_disconnect(&self) -> Result<Answer, String> {
        let Some(_held) = hold() else {
            return Ok(no_store(409, &postiz_refusal(POSTIZ_BUSY, "busy")));
        };
        if self.postiz_method()? == Some("taken") {
            return Ok(no_store(
                409,
                &json!({ "error": postiz::TAKEN, "code": "taken" }),
            ));
        }
        let PostizPlace {
            cloud: _,
            key: _,
            url_setting: _,
            entry,
        } = self.postiz_place()?;
        if let Entry::Remote(server) = &entry {
            let dir = self.data_dir();
            if let Some(reason) = people_kept(dir) {
                return Err(reason);
            }
            let url = server.url().unwrap_or_default();
            let oauth = OAuthStore::read(dir)?;
            if oauth.revokes(postiz::POSTIZ_SERVER, url) {
                return Err(
                    "signing out of a sign-in whose provider takes its token back".to_owned(),
                );
            }
            if let Some(oauth) = oauth.without(postiz::POSTIZ_SERVER) {
                oauth.save(dir)?;
            }
            self.postiz_write(None, Some(url))?;
        }
        Ok(no_store_js(200, &self.postiz_status()?))
    }

    fn postiz_recheck(&self) -> Result<Answer, String> {
        let PostizPlace {
            cloud: _,
            key,
            url_setting: _,
            entry,
        } = self.postiz_place()?;
        let how = self.postiz_method()?;
        if let Entry::Remote(server) = &entry
            && server.enabled
        {
            let url = server.url().unwrap_or_default();
            let signed_in = OAuthStore::read(self.data_dir())?
                .auth_state(postiz::POSTIZ_SERVER, url)
                == "signed-in";
            if (how == Some("sign-in") && signed_in) || (how == Some("key") && !key.is_empty()) {
                return Err("checking the Postiz connection again, which calls Postiz".to_owned());
            }
        }
        Ok(no_store_js(200, &self.postiz_status()?))
    }

    fn postiz_key_check(&self, req: &Incoming<'_>) -> Result<Answer, String> {
        if !sends_json(req) {
            return Ok(no_store(415, &json!({ "error": NOT_JSON })));
        }
        let body = match read_js_body(req, POSTIZ_KEY_BODY_LIMIT_BYTES) {
            Ok(body) => body,
            Err(Answer::Json(status, text)) => {
                return Ok(Answer::Bytes {
                    status,
                    headers: vec![
                        ("cache-control".to_owned(), "no-store".to_owned()),
                        ("content-type".to_owned(), "application/json".to_owned()),
                    ],
                    body: text.into_bytes(),
                });
            }
            Err(answer) => return Ok(answer),
        };
        let key = match field(&body, "key") {
            Some(Js::Str(key)) => trim(key),
            _ => "",
        };
        if key.is_empty() || utf16_len(key) > 512 || key.chars().any(crate::js::is_ws) {
            return Ok(no_store(
                400,
                &postiz_refusal(postiz::KEY_ALONE, "key_rejected"),
            ));
        }
        let address = match field(&body, "address") {
            None | Some(Js::Undefined) => None,
            Some(Js::Str(address)) => Some(address.as_str()),
            Some(_) => {
                return Ok(no_store(
                    400,
                    &postiz_refusal(postiz::ADDRESS_AS_TEXT, "address"),
                ));
            }
        };
        let env = self.app_config().env().clone();
        let cloud = postiz::cloud(env.get("OMB_POSTIZ_CLOUD_URL").map(String::as_str));
        if let Err(error) = postiz::address(address, true, &cloud) {
            return Ok(no_store(
                400,
                &json!({ "ok": false, "error": error.text, "code": "address", "errorKey": error.key }),
            ));
        }
        Err("checking a Postiz API key, which calls Postiz".to_owned())
    }
}

pub(super) fn no_store_js(status: u16, body: &Js) -> Answer {
    Answer::Bytes {
        status,
        headers: vec![
            ("cache-control".to_owned(), "no-store".to_owned()),
            ("content-type".to_owned(), "application/json".to_owned()),
        ],
        body: body.stringify(false).into_bytes(),
    }
}

/// `{ ...userError(key), code }`.
fn postiz_refusal(error: UserError, code: &str) -> Value {
    json!({ "error": error.text, "errorKey": error.key, "code": code })
}

/// `userError("serverError.bot.missing")`.
fn bot_missing() -> Value {
    json!({ "error": "no such bot", "errorKey": "serverError.bot.missing" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointers_are_found_as_the_original_finds_them() {
        let id = "0123abcd-0000-4000-8000-00000000abcd";
        assert_eq!(pointers(&format!("Bearer vault:{id}")), vec![id]);
        assert!(pointers(&format!("xvault:{id}")).is_empty());
        assert!(pointers(&format!("-vault:{id}")).is_empty());
        assert_eq!(pointers(&format!("vault:vault:{id}")), vec![id]);
        assert!(pointers("vault:nothing").is_empty());
    }

    #[test]
    fn redirect_ports_are_the_originals() {
        // Node: mcpOAuthRedirectUri("https://mcp.example.com/mcp")
        let uri = redirect_uri("https://mcp.example.com/mcp");
        assert!(uri.starts_with("http://127.0.0.1:"));
        assert!(uri.ends_with("/mcp-oauth/callback"));
    }
}
