//! Bot API management routes (`server/bot-api-host.ts` & `server/bot-api.ts`, F33):
//! - `GET /api/bots/{id}/bot-api`
//! - `POST /api/bots/{id}/bot-api` (`{ "enabled": true | false }`)
//! - `POST /api/bots/{id}/bot-api/new-key`
//! - `POST /api/bots/{id}/bot-api/acts-as-owner` (`{ "enabled": true | false }`)
//!
//! Public Bot API calls (`GET/POST /hooks/api/bots/{id}/messages`) arrive on the webhook ingress
//! listener, not the main HTTP port (where they return `404 no route` via `units/mod.rs`).

use std::fs;
use std::path::PathBuf;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::js::{Obj, get, get_str, now_ms};
use crate::store::write_atomic_mode;
use crate::turn::App;
use crate::visibility::VisibleSet;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, NO_SUCH_BOT, json_answer, read_body, refuse};

const KEY_PREFIX: &str = "bak_";
const BOT_API_OFF: &str = "The Bot API is off for this bot";
const UNREADABLE_MSG: &str =
    "The saved Bot API settings could not be read. Repair bot-api.json before changing them.";
const OWNER_ONLY_ACTS_AS_OWNER: &str = "Only this server's owner can let a key act as them.";

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/bots/{id}/bot-api",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("bot-api")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.get_bot_api(&req, p[0])),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/bot-api",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("bot-api")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.post_bot_api(&req, p[0], None)),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/bot-api/new-key",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("bot-api"),
            Seg::Lit("new-key"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.post_bot_api(&req, p[0], Some("new-key"))),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/bot-api/acts-as-owner",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("bot-api"),
            Seg::Lit("acts-as-owner"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_api(&req, p[0], Some("acts-as-owner"))
        }),
    },
];

struct BotApiDisk {
    path: PathBuf,
    bots: Vec<Obj>,
    attempts: Vec<Obj>,
    unreadable: bool,
}

impl BotApiDisk {
    fn load(data_dir: &std::path::Path) -> Self {
        let path = data_dir.join("bot-api.json");
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Self {
                    path,
                    bots: Vec::new(),
                    attempts: Vec::new(),
                    unreadable: false,
                };
            }
            Err(_) => {
                return Self {
                    path,
                    bots: Vec::new(),
                    attempts: Vec::new(),
                    unreadable: true,
                };
            }
        };
        let parsed: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => {
                return Self {
                    path,
                    bots: Vec::new(),
                    attempts: Vec::new(),
                    unreadable: true,
                };
            }
        };
        let Some(obj) = parsed.as_object() else {
            return Self {
                path,
                bots: Vec::new(),
                attempts: Vec::new(),
                unreadable: true,
            };
        };
        if obj.get("version").and_then(Value::as_i64) != Some(1) {
            return Self {
                path,
                bots: Vec::new(),
                attempts: Vec::new(),
                unreadable: true,
            };
        }
        let Some(bots_arr) = obj.get("bots").and_then(Value::as_array) else {
            return Self {
                path,
                bots: Vec::new(),
                attempts: Vec::new(),
                unreadable: true,
            };
        };
        let mut bots = Vec::with_capacity(bots_arr.len());
        for row in bots_arr {
            let Some(rec) = row.as_object() else {
                return Self {
                    path,
                    bots: Vec::new(),
                    attempts: Vec::new(),
                    unreadable: true,
                };
            };
            if !valid_bot_record(rec) {
                return Self {
                    path,
                    bots: Vec::new(),
                    attempts: Vec::new(),
                    unreadable: true,
                };
            }
            bots.push(rec.clone());
        }
        let mut attempts = Vec::new();
        if let Some(att_val) = obj.get("attempts") {
            let Some(att_arr) = att_val.as_array() else {
                return Self {
                    path,
                    bots: Vec::new(),
                    attempts: Vec::new(),
                    unreadable: true,
                };
            };
            for row in att_arr {
                let Some(rec) = row.as_object() else {
                    return Self {
                        path,
                        bots: Vec::new(),
                        attempts: Vec::new(),
                        unreadable: true,
                    };
                };
                attempts.push(rec.clone());
            }
        }
        Self {
            path,
            bots,
            attempts,
            unreadable: false,
        }
    }

    fn record(&self, bot_id: &str) -> Option<&Obj> {
        self.bots
            .iter()
            .find(|row| row.get("botId").and_then(Value::as_str) == Some(bot_id))
    }

    fn enabled(&self, bot_id: &str) -> bool {
        self.record(bot_id).is_some()
    }

    fn acts_as_owner(&self, bot_id: &str) -> bool {
        self.record(bot_id)
            .and_then(|r| r.get("actsAsOwner"))
            .and_then(Value::as_bool)
            == Some(true)
    }

    fn calls_since_on(&self, bot_id: &str) -> Vec<Value> {
        let Some(rec) = self.record(bot_id) else {
            return Vec::new();
        };
        let created_at = rec.get("createdAt").and_then(Value::as_f64).unwrap_or(0.0);
        let mut matched: Vec<Value> = self
            .attempts
            .iter()
            .filter(|a| {
                a.get("botId").and_then(Value::as_str) == Some(bot_id)
                    && a.get("receivedAt").and_then(Value::as_f64).unwrap_or(-1.0) >= created_at
            })
            .cloned()
            .map(Value::Object)
            .collect();
        let len = matched.len();
        if len > 10 {
            matched = matched.split_off(len - 10);
        }
        matched.reverse();
        matched
    }

    fn enable(&mut self, bot_id: &str, minted_by: Option<&str>) -> Result<String, (u16, String)> {
        if self.unreadable {
            return Err((503, UNREADABLE_MSG.to_owned()));
        }
        let key = generate_key().map_err(|e| (500, e))?;
        let key_hash = sha256_hex(&key);
        let now = now_ms();
        if let Some(rec) = self
            .bots
            .iter_mut()
            .find(|r| r.get("botId").and_then(Value::as_str) == Some(bot_id))
        {
            rec.insert("keyHash".to_owned(), Value::String(key_hash));
            rec.insert("keyCreatedAt".to_owned(), Value::from(now));
            rec.remove("actsAsOwner");
            if let Some(by) = minted_by {
                rec.insert("mintedBy".to_owned(), Value::String(by.to_owned()));
            } else {
                rec.remove("mintedBy");
            }
        } else {
            let mut rec = Map::new();
            rec.insert("botId".to_owned(), Value::String(bot_id.to_owned()));
            rec.insert("keyHash".to_owned(), Value::String(key_hash));
            if let Some(by) = minted_by {
                rec.insert("mintedBy".to_owned(), Value::String(by.to_owned()));
            }
            rec.insert("createdAt".to_owned(), Value::from(now));
            rec.insert("keyCreatedAt".to_owned(), Value::from(now));
            rec.insert("callCount".to_owned(), Value::from(0));
            self.bots.insert(0, rec);
        }
        self.save().map_err(|e| (500, e))?;
        Ok(key)
    }

    fn disable(&mut self, bot_id: &str) -> Result<bool, (u16, String)> {
        let Some(pos) = self
            .bots
            .iter()
            .position(|r| r.get("botId").and_then(Value::as_str) == Some(bot_id))
        else {
            return Ok(false);
        };
        if self.unreadable {
            return Err((503, UNREADABLE_MSG.to_owned()));
        }
        self.bots.remove(pos);
        self.save().map_err(|e| (500, e))?;
        Ok(true)
    }

    fn set_acts_as_owner(&mut self, bot_id: &str, on: bool) -> Result<bool, (u16, String)> {
        let Some(rec) = self
            .bots
            .iter_mut()
            .find(|r| r.get("botId").and_then(Value::as_str) == Some(bot_id))
        else {
            return Ok(false);
        };
        if self.unreadable {
            return Err((503, UNREADABLE_MSG.to_owned()));
        }
        if on {
            rec.insert("actsAsOwner".to_owned(), Value::Bool(true));
        } else {
            rec.remove("actsAsOwner");
        }
        self.save().map_err(|e| (500, e))?;
        Ok(true)
    }

    fn save(&self) -> Result<(), String> {
        if self.unreadable {
            return Ok(());
        }
        let mut root = Map::new();
        root.insert("version".to_owned(), Value::from(1));
        root.insert(
            "bots".to_owned(),
            Value::Array(self.bots.iter().cloned().map(Value::Object).collect()),
        );
        root.insert(
            "attempts".to_owned(),
            Value::Array(self.attempts.iter().cloned().map(Value::Object).collect()),
        );
        let text = serde_json::to_string_pretty(&Value::Object(root)).map_err(|e| e.to_string())?;
        write_atomic_mode(&self.path, &text, 0o600).map_err(|e| e.to_string())
    }
}

fn valid_bot_record(rec: &Obj) -> bool {
    let Some(bot_id) = rec.get("botId").and_then(Value::as_str) else {
        return false;
    };
    if bot_id.is_empty() {
        return false;
    }
    let Some(hash) = rec.get("keyHash").and_then(Value::as_str) else {
        return false;
    };
    if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return false;
    }
    rec.get("createdAt")
        .and_then(Value::as_f64)
        .is_some_and(|v| v.is_finite() && v >= 0.0)
        && rec
            .get("keyCreatedAt")
            .and_then(Value::as_f64)
            .is_some_and(|v| v.is_finite() && v >= 0.0)
        && rec.get("callCount").and_then(Value::as_u64).is_some()
}

fn generate_key() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| format!("failed to generate key: {e}"))?;
    Ok(format!("{KEY_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
}

fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn bot_api_endpoint(base_url: &str, bot_id: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    format!("{trimmed}/hooks/api/bots/{bot_id}/messages")
}

fn js_type_name(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn parse_switch_enabled(body: &Value) -> Result<bool, String> {
    let Some(obj) = body.as_object() else {
        return Err(format!(
            "Invalid input: expected object, received {}",
            js_type_name(Some(body))
        ));
    };
    match obj.get("enabled") {
        Some(Value::Bool(v)) => Ok(*v),
        other => Err(format!(
            "enabled Invalid input: expected boolean, received {}",
            js_type_name(other)
        )),
    }
}

fn can_confine_bot(app: &App, bot: &Obj) -> bool {
    let instance_id = get(bot, "modelSelection")
        .and_then(Value::as_object)
        .and_then(|ms| ms.get("instanceId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if instance_id.is_empty() {
        return false;
    }
    let cfg = app.live_config_json();
    let driver = cfg
        .get("instances")
        .and_then(Value::as_object)
        .and_then(|m| m.get(instance_id))
        .and_then(Value::as_object)
        .and_then(|inst| inst.get("driver"))
        .and_then(Value::as_str);
    matches!(driver, Some("claudeAgent" | "codex" | "openaiChat"))
}

fn manage_refusal(req: &Incoming<'_>, bot: &Obj) -> Option<String> {
    if req.is_admin {
        return None;
    }
    let name = get_str(bot, "name").unwrap_or("this bot");
    Some(format!("You don't have permission to edit {name}."))
}

fn owner_refusal(req: &Incoming<'_>) -> Option<&'static str> {
    if !req.is_paired_session && !req.is_service && req.is_admin {
        None
    } else {
        Some(OWNER_ONLY_ACTS_AS_OWNER)
    }
}

fn build_view(app: &App, disk: &BotApiDisk, bot_id: &str, bot: &Obj, req: &Incoming<'_>) -> Obj {
    let can_manage = manage_refusal(req, bot).is_none();
    let acts_as_owner = disk.acts_as_owner(bot_id);
    let can_take_calls = acts_as_owner || can_confine_bot(app, bot);
    let ingress = app.webhook_ingress();
    let url = bot_api_endpoint(&ingress.base_url, bot_id);
    let may_act_as_owner = can_manage && owner_refusal(req).is_none();
    let calls = if can_manage {
        disk.calls_since_on(bot_id)
    } else {
        Vec::new()
    };

    let mut out = Map::new();
    out.insert("included".to_owned(), Value::Bool(true));
    out.insert("canTakeCalls".to_owned(), Value::Bool(can_take_calls));
    if let Some(rec) = disk.record(bot_id) {
        out.insert("enabled".to_owned(), Value::Bool(true));
        out.insert("actsAsOwner".to_owned(), Value::Bool(acts_as_owner));
        if let Some(kca) = rec.get("keyCreatedAt") {
            out.insert("keyCreatedAt".to_owned(), kca.clone());
        }
        out.insert(
            "callCount".to_owned(),
            rec.get("callCount").cloned().unwrap_or_else(|| json!(0)),
        );
        if let Some(lca) = rec.get("lastCalledAt") {
            out.insert("lastCalledAt".to_owned(), lca.clone());
        }
    } else {
        out.insert("enabled".to_owned(), Value::Bool(false));
        out.insert("actsAsOwner".to_owned(), Value::Bool(false));
        out.insert("callCount".to_owned(), Value::from(0));
    }
    out.insert("url".to_owned(), Value::String(url));
    out.insert("canManage".to_owned(), Value::Bool(can_manage));
    out.insert("mayActAsOwner".to_owned(), Value::Bool(may_act_as_owner));
    out.insert("calls".to_owned(), Value::Array(calls));
    out
}

impl App {
    fn get_bot_api(&self, req: &Incoming<'_>, bot_id: &str) -> Answer {
        let store = self.store();
        let seen = VisibleSet::new(&store.bots, req.viewer.clone());
        let Some(bot) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        if !seen.bot(&bot) {
            return refuse(404, NO_SUCH_BOT);
        }
        let disk = BotApiDisk::load(self.data_dir());
        let view = build_view(self, &disk, bot_id, &bot, req);
        json_answer(200, Value::Object(view))
    }

    fn post_bot_api(&self, req: &Incoming<'_>, bot_id: &str, action: Option<&str>) -> Answer {
        let bot = {
            let store = self.store();
            let seen = VisibleSet::new(&store.bots, req.viewer.clone());
            let Some(bot) = store.bot(bot_id).cloned() else {
                return refuse(404, NO_SUCH_BOT);
            };
            if !seen.bot(&bot) {
                return refuse(404, NO_SUCH_BOT);
            }
            bot
        };
        if let Some(reason) = manage_refusal(req, &bot) {
            return refuse(403, &reason);
        }
        let mut disk = BotApiDisk::load(self.data_dir());
        match action {
            Some("acts-as-owner") => {
                let body = match read_body(req.body_slice()) {
                    Ok(v) => v,
                    Err(ans) => return ans,
                };
                let enabled = match parse_switch_enabled(&body) {
                    Ok(v) => v,
                    Err(msg) => return refuse(400, &msg),
                };
                if enabled && let Some(reason) = owner_refusal(req) {
                    return refuse(403, reason);
                }
                if !disk.enabled(bot_id) {
                    return refuse(409, BOT_API_OFF);
                }
                if disk.acts_as_owner(bot_id) != enabled
                    && let Err((status, msg)) = disk.set_acts_as_owner(bot_id, enabled)
                {
                    return refuse(status, &msg);
                }
                let view = build_view(self, &disk, bot_id, &bot, req);
                json_answer(200, Value::Object(view))
            }
            Some("new-key") => {
                if !disk.enabled(bot_id) {
                    return refuse(409, BOT_API_OFF);
                }
                let key = match disk.enable(bot_id, req.actor_key.as_deref()) {
                    Ok(k) => k,
                    Err((status, msg)) => return refuse(status, &msg),
                };
                let mut out = Map::new();
                out.insert("key".to_owned(), Value::String(key));
                for (k, v) in build_view(self, &disk, bot_id, &bot, req) {
                    out.insert(k, v);
                }
                json_answer(200, Value::Object(out))
            }
            _ => {
                let body = match read_body(req.body_slice()) {
                    Ok(v) => v,
                    Err(ans) => return ans,
                };
                let enabled = match parse_switch_enabled(&body) {
                    Ok(v) => v,
                    Err(msg) => return refuse(400, &msg),
                };
                if enabled {
                    if disk.enabled(bot_id) {
                        let view = build_view(self, &disk, bot_id, &bot, req);
                        return json_answer(200, Value::Object(view));
                    }
                    let key = match disk.enable(bot_id, req.actor_key.as_deref()) {
                        Ok(k) => k,
                        Err((status, msg)) => return refuse(status, &msg),
                    };
                    let mut out = Map::new();
                    out.insert("key".to_owned(), Value::String(key));
                    for (k, v) in build_view(self, &disk, bot_id, &bot, req) {
                        out.insert(k, v);
                    }
                    return json_answer(200, Value::Object(out));
                }
                if let Err((status, msg)) = disk.disable(bot_id) {
                    return refuse(status, &msg);
                }
                let view = build_view(self, &disk, bot_id, &bot, req);
                json_answer(200, Value::Object(view))
            }
        }
    }
}
