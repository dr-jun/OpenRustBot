//! Bot setup request (feature F01) and desktop setup import / Grok Bot import (feature F02):
//! - `POST|DELETE /api/bots/{id}/setup-request` (`server/routes/setup-request.ts`,
//!   `server/setup-request.ts`)
//! - `GET|POST /api/setup-import` (`server/routes/setup-import.ts`, `server/setup-import.ts`)
//! - `GET /api/setup-import/grok` (`server/routes/setup-import.ts`, `server/grok-local.ts`)
//! - `GET|POST|DELETE /api/setup-import/grok/connector` (`server/routes/setup-import.ts`,
//!   `server/grok-move-tunnel.ts`)
//! - `POST /api/setup-import/grok/history` (`server/routes/setup-import.ts`,
//!   `server/grok-history.ts`)
//!
//! External runtime boundary (answered explicitly with `501 NotPorted`, never mutating state):
//! - `POST /api/setup-import/grok/connector` when running on the local desktop app AND a
//!   `cloudflared` binary is available (spawning a live `trycloudflare.com` quick tunnel).
//! - `POST /api/bots/{id}/setup-request` with a picked `text` when `accept_direct_send` reaches
//!   an unported turn execution boundary (rolls back `task.setupRequest` before returning `501`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::js::{
    Obj, clean, get, get_bool, get_i64, get_str, now_ms, obj, trim, undefined, utf16_len,
};
use crate::mcp::registry::{self, MAX_MCP_SERVERS, Server};
use crate::memory_upkeep::json::Js;
use crate::redact::{holds_credential, redact_secrets_in_text};
use crate::skills::{
    ImportedSkillEntry, imported_folder_digest, imported_skill_intact, is_skill_name,
    parse_skill_md, read_imported_skills, scan_skill_text, sha256_hex,
};
use crate::turn::{App, DirectSend, accept_direct_send};
use crate::words::setup_request_line;

use super::mcp_servers::{hold as mcp_hold, no_store, sends_json};
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{
    Answer, Incoming, NO_SUCH_BOT, failed, is_id, json_answer, param, read_body_limited, refuse,
};

/// `readBody(req, 2048)` in `server/routes/setup-request.ts:36`.
pub(super) const SETUP_REQUEST_BODY_LIMIT_BYTES: usize = 2_048;
/// `readBody(req, 4_096)` in `server/routes/setup-import.ts:80, 93`.
pub(super) const SETUP_IMPORT_BODY_LIMIT_BYTES: usize = 4_096;

const PICK_LIMIT: usize = 500;
const LOCAL_ONLY: &str = "Only the desktop app on the computer running OpenMausBot can bring in that computer's skills and tools.";
const GROK_HISTORY_TITLE: &str = "Chat from Grok Bot";

const CONFIG_MAX_BYTES: usize = 1024 * 1024;
const CLAUDE_JSON_MAX_BYTES: usize = 256 * 1024 * 1024;
const SKILL_FILE_MAX_BYTES: usize = 256 * 1024;
const MANIFEST_MAX_BYTES: usize = 256 * 1024;
const MAX_SKILL_FOLDERS: usize = 500;
const MAX_LINK_HOPS: usize = 16;
const SKILL_COPY_FILE_BYTES: usize = 512 * 1024;
const SKILL_COPY_SKILL_BYTES: usize = 4 * 1024 * 1024;
const SKILL_COPY_SKILL_FILES: usize = 200;
const SKILL_COPY_TOTAL_BYTES: usize = 48 * 1024 * 1024;
const SKILL_COPY_DEPTH: usize = 6;
const MAX_WARNINGS: usize = 20;

const GROK_CACHE_FOLDER: &str = "sand-client-persistence";
const GROK_SLICE_PREFIX: &str = "sand.client.slice.account.";
const GROK_ROSTER_SLICE: &str = "roster.last-roster";
const GROK_CHAT_SLICE: &str = "transcript.replicas.";
const GROK_MAX_SLICE_BYTES: usize = 32 * 1024 * 1024;
const GROK_MAX_EXPORT_FILES: usize = 20;
const GROK_MAX_EXPORT_BYTES: usize = 16 * 1024 * 1024;
const GROK_EXPORT_MAX_CHARS: usize = 4 * 1024 * 1024;

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "POST /api/bots/{id}/setup-request",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("setup-request")]),
        paired_allowed: true,
        handler: RouteHandler::Async(|app, req, p| {
            Box::pin(async move { app.post_setup_request(&req, p[0]).await })
        }),
    },
    RouteSpec {
        label: "DELETE /api/bots/{id}/setup-request",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("setup-request")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.delete_setup_request(&req, p[0])),
    },
    RouteSpec {
        label: "ANY /api/setup-import",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("setup-import")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_setup_import(&req)),
    },
    RouteSpec {
        label: "ANY /api/setup-import/grok",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("setup-import"), Seg::Lit("grok")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_setup_import_grok(&req)),
    },
    RouteSpec {
        label: "ANY /api/setup-import/grok/connector",
        method: None,
        pattern: RoutePattern::Exact(&[
            Seg::Lit("setup-import"),
            Seg::Lit("grok"),
            Seg::Lit("connector"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_setup_import_grok_connector(&req)),
    },
    RouteSpec {
        label: "ANY /api/setup-import/grok/history",
        method: None,
        pattern: RoutePattern::Exact(&[
            Seg::Lit("setup-import"),
            Seg::Lit("grok"),
            Seg::Lit("history"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_setup_import_grok_history(&req)),
    },
];

// ---------------------------------------------------------------------------
// F01: Bot setup request (`server/routes/setup-request.ts`, `setup-request.ts`)
// ---------------------------------------------------------------------------

fn valid_setup_thread_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && is_id(id)
}

fn blank_bot(bot: &Obj) -> bool {
    trim(get_str(bot, "soul").unwrap_or("")).is_empty()
        && trim(get_str(bot, "description").unwrap_or("")).is_empty()
}

fn user_error(status: u16, error: &str, key: &str) -> Answer {
    json_answer(status, json!({ "error": error, "errorKey": key }))
}

struct PickingGuard {
    app: Arc<App>,
    key: String,
}

impl Drop for PickingGuard {
    fn drop(&mut self) {
        let mut set = self
            .app
            .setup_picking
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.remove(&self.key);
    }
}

fn catalog_agents_mcp_ids() -> &'static HashSet<String> {
    static IDS: OnceLock<HashSet<String>> = OnceLock::new();
    IDS.get_or_init(|| {
        let mut set = HashSet::new();
        if let Ok(Value::Array(items)) =
            serde_json::from_str::<Value>(include_str!("instances_catalog.json"))
        {
            for item in items {
                let id = item.get("instanceId").and_then(Value::as_str);
                let agents_mcp = item
                    .pointer("/capabilities/agentsMcp")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(id) = id
                    && agents_mcp
                {
                    set.insert(id.to_owned());
                }
            }
        }
        set
    })
}

impl App {
    /// `registry.get(projectBotForTask(botId, threadId)?.modelSelection.instanceId)?.adapter.capabilities.agentsMcp === true`.
    fn can_set_up_thread(&self, bot_id: &str, thread_id: &str) -> bool {
        let instance_id = {
            let store = self.store();
            let Some(projected) = store.project_bot_for_task(bot_id, thread_id) else {
                return false;
            };
            projected
                .get("modelSelection")
                .and_then(Value::as_object)
                .and_then(|m| get_str(m, "instanceId"))
                .unwrap_or("")
                .to_owned()
        };
        if instance_id.is_empty() {
            return false;
        }
        if self.engines.contains_key(&instance_id) {
            return true;
        }
        let cfg = self.live_config_json();
        if let Some(inst) = cfg
            .get("instances")
            .and_then(Value::as_object)
            .and_then(|m| m.get(&instance_id))
            .and_then(Value::as_object)
        {
            let driver = inst.get("driver").and_then(Value::as_str).unwrap_or("");
            if matches!(driver, "openaiChat" | "openaiCompat") {
                return inst
                    .get("config")
                    .and_then(Value::as_object)
                    .and_then(|c| c.get("tools"))
                    .and_then(Value::as_bool)
                    != Some(false);
            }
            return !driver.is_empty();
        }
        catalog_agents_mcp_ids().contains(&instance_id)
    }

    fn delete_setup_request(&self, req: &Incoming<'_>, bot_id: &str) -> Answer {
        let body = match read_body_limited(req.body_slice(), SETUP_REQUEST_BODY_LIMIT_BYTES) {
            Ok(b) => b,
            Err(answer) => return answer,
        };
        let thread_id = body
            .as_object()
            .and_then(|o| o.get("threadId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !valid_setup_thread_id(thread_id) {
            return refuse(400, "threadId is required");
        }
        let mut store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let Some(task) = store.task_by_thread(bot_id, thread_id).cloned() else {
            return user_error(
                404,
                "There is no such conversation.",
                "serverError.setup.missingConversation",
            );
        };
        if let Some(sr) = get(&task, "setupRequest").and_then(Value::as_object)
            && let Some(by) = get_str(sr, "by").filter(|s| !s.is_empty())
            && !req.is_admin
        {
            let presser = req
                .sender
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|s| get_str(s, "id"));
            if presser != Some(by) {
                return user_error(
                    403,
                    "Only the person who pressed Set me up, or an owner or admin, can stop it.",
                    "serverError.setup.stopOwner",
                );
            }
        }
        if get(&task, "setupRequest").is_some() {
            let mut clear = Obj::new();
            clear.insert("setupRequest".into(), undefined());
            if let Err(err) = store.patch_task(bot_id, thread_id, &clear) {
                return failed(err);
            }
        }
        let first_offer_id = store
            .messages_for(thread_id)
            .ok()
            .and_then(|msgs| msgs.first().cloned())
            .filter(|m| get_bool(m, "setupOffer"))
            .and_then(|m| get_str(&m, "id").map(str::to_owned));
        if let Some(msg_id) = first_offer_id {
            let mut clear = Obj::new();
            clear.insert("setupOffer".into(), undefined());
            if let Err(err) = store.patch_message(thread_id, &msg_id, clear) {
                return failed(err);
            }
        }
        json_answer(200, json!({ "ok": true }))
    }

    async fn post_setup_request(self: &Arc<Self>, req: &Incoming<'_>, bot_id: &str) -> Answer {
        let body = match read_body_limited(req.body_slice(), SETUP_REQUEST_BODY_LIMIT_BYTES) {
            Ok(b) => b,
            Err(answer) => return answer,
        };
        let body_map = body.as_object();
        let thread_id = body_map
            .and_then(|o| o.get("threadId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !valid_setup_thread_id(&thread_id) {
            return refuse(400, "threadId is required");
        }
        if self.store().bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }

        let picked = match body_map.and_then(|o| o.get("text")) {
            None => None,
            Some(Value::String(s)) => {
                let trimmed = trim(s);
                if trimmed.is_empty() || utf16_len(trimmed) > PICK_LIMIT {
                    return refuse(
                        400,
                        &format!(
                            "text must be the words of a choice, at most {PICK_LIMIT} characters"
                        ),
                    );
                }
                Some(trimmed.to_owned())
            }
            Some(_) => {
                return refuse(
                    400,
                    &format!("text must be the words of a choice, at most {PICK_LIMIT} characters"),
                );
            }
        };

        let has_task = self.store().task_by_thread(bot_id, &thread_id).is_some();
        if has_task && !self.can_set_up_thread(bot_id, &thread_id) {
            return user_error(
                409,
                "This bot's AI can't set it up by itself. Tell the bot what you'd like it to do instead.",
                "serverError.setup.noTools",
            );
        }

        let key = format!("{bot_id}:{thread_id}");
        {
            let set = self
                .setup_picking
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if set.contains(&key) {
                return user_error(
                    409,
                    "That answer is already on its way.",
                    "serverError.chat.answerSent",
                );
            }
        }

        enum AskOutcome {
            Already,
            Message(Obj),
            Picked,
            Refused(Answer),
        }

        let ask = {
            let mut store = self.store();
            let bot = store.bot(bot_id).cloned();
            let task = bot
                .as_ref()
                .and_then(|_| store.task_by_thread(bot_id, &thread_id).cloned());
            match (bot, task) {
                (Some(bot), Some(task)) => {
                    if let Some(sr) = get(&task, "setupRequest").and_then(Value::as_object) {
                        if get_str(sr, "by").is_some_and(|b| !b.is_empty()) {
                            AskOutcome::Refused(user_error(
                                409,
                                "Someone else is setting this bot up.",
                                "serverError.setup.someoneElse",
                            ))
                        } else {
                            AskOutcome::Already
                        }
                    } else {
                        let is_blank = blank_bot(&bot);
                        let msgs = match store.messages_for(&thread_id) {
                            Ok(m) => m.to_vec(),
                            Err(err) => return failed(err),
                        };
                        let has_user = msgs.iter().any(|m| get_str(m, "role") == Some("user"));
                        let open_offer = is_blank
                            && !has_user
                            && msgs.first().is_some_and(|g| {
                                get_bool(g, "setupOffer") && get_str(g, "role") == Some("bot")
                            });
                        if !open_offer {
                            if is_blank {
                                AskOutcome::Refused(user_error(
                                    409,
                                    "This chat has already started. Type /setup and what you'd like this bot to do.",
                                    "serverError.setup.started",
                                ))
                            } else {
                                AskOutcome::Refused(user_error(
                                    409,
                                    "This bot already has instructions. To change its job, type /setup and what you'd like it to do.",
                                    "serverError.setup.hasInstructions",
                                ))
                            }
                        } else if picked.is_some() {
                            let patch = obj(json!({ "setupRequest": { "at": now_ms() } }));
                            if let Err(err) = store.patch_task(bot_id, &thread_id, &patch) {
                                return failed(err);
                            }
                            AskOutcome::Picked
                        } else {
                            let line_text = setup_request_line(&store.language);
                            let appended = match store.append_message(
                                &thread_id,
                                obj(json!({ "role": "bot", "kind": "text", "text": line_text })),
                            ) {
                                Ok(m) => m,
                                Err(err) => return failed(err),
                            };
                            let at = get_i64(&appended, "at").unwrap_or_else(now_ms);
                            let patch = obj(json!({ "setupRequest": { "at": at } }));
                            if let Err(err) = store.patch_task(bot_id, &thread_id, &patch) {
                                return failed(err);
                            }
                            AskOutcome::Message(appended)
                        }
                    }
                }
                _ => AskOutcome::Refused(user_error(
                    404,
                    "There is no such conversation.",
                    "serverError.setup.missingConversation",
                )),
            }
        };

        match ask {
            AskOutcome::Refused(answer) => answer,
            AskOutcome::Already => json_answer(200, json!({ "ok": true, "already": true })),
            AskOutcome::Message(msg) => json_answer(
                200,
                json!({ "ok": true, "message": clean(&Value::Object(msg)) }),
            ),
            AskOutcome::Picked => {
                let Some(text) = picked else {
                    return json_answer(200, json!({ "ok": true }));
                };
                {
                    let mut set = self
                        .setup_picking
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !set.insert(key.clone()) {
                        return user_error(
                            409,
                            "That answer is already on its way.",
                            "serverError.chat.answerSent",
                        );
                    }
                }
                let _guard = PickingGuard {
                    app: Arc::clone(self),
                    key,
                };
                let result = accept_direct_send(
                    self,
                    DirectSend {
                        bot_id: bot_id.to_owned(),
                        thread_id: thread_id.clone(),
                        text,
                        send_id: None,
                        reply_to_id: None,
                        peer_ask: None,
                        sender: req.sender.clone(),
                        unattended: false,
                        follow_up: None,
                        is_person: false,
                    },
                )
                .await;
                match result {
                    Ok(sent) => {
                        if let Some(msg) = sent.get("message") {
                            json_answer(200, json!({ "ok": true, "message": msg }))
                        } else {
                            json_answer(200, json!({ "ok": true }))
                        }
                    }
                    Err(err) => {
                        let mut clear = Obj::new();
                        clear.insert("setupRequest".into(), undefined());
                        let _ = self.store().patch_task(bot_id, &thread_id, &clear);
                        match err.status {
                            Some(501) => Answer::NotPorted(err.message),
                            Some(status) => match err.code {
                                Some(code) => json_answer(
                                    status,
                                    json!({ "error": err.message, "code": code }),
                                ),
                                None => refuse(status, &err.message),
                            },
                            None => failed(err.message),
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// F02: Setup import & Grok Bot import (`server/routes/setup-import.ts`)
// ---------------------------------------------------------------------------

struct SetupMachine {
    home: PathBuf,
    platform: &'static str,
    env: HashMap<String, String>,
}

impl App {
    fn setup_import_local_allowed(&self, req: &Incoming<'_>) -> bool {
        if !self.desktop_managed || req.is_paired_session || req.is_service {
            return false;
        }
        let cfg = self.app_config();
        let env = cfg.env();
        let cloud_home = env.contains_key("OMB_CLOUD_ROLE")
            || env.contains_key("OMB_CLOUD_MACHINE_ID")
            || env.contains_key("OMB_CLOUD_ADMIN_URL");
        let hosted_workspace = env.contains_key("OMB_ADMIN_URL")
            || env.contains_key("OMB_ADMIN_WORKSPACE")
            || env.contains_key("OMB_ADMIN_MEMBERSHIP");
        !cloud_home && !hosted_workspace
    }

    fn setup_machine(&self) -> SetupMachine {
        let env = self.app_config().env().clone();
        let home = env
            .get("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("/"));
        let platform = if cfg!(target_os = "macos") {
            "darwin"
        } else if cfg!(target_os = "windows") {
            "win32"
        } else {
            "linux"
        };
        SetupMachine {
            home,
            platform,
            env,
        }
    }

    fn claude_user_mcp_enabled(&self) -> bool {
        self.live_config_json()
            .pointer("/features/claudeUserMcp")
            .and_then(Value::as_bool)
            == Some(true)
    }

    fn handle_setup_import(&self, req: &Incoming<'_>) -> Answer {
        if req.method != "GET" && req.method != "POST" {
            return refuse(405, "method not allowed");
        }
        if !self.setup_import_local_allowed(req) {
            return refuse(403, LOCAL_ONLY);
        }
        let machine = self.setup_machine();
        if req.method == "GET" {
            return no_store(200, &self.detect_setup(&machine));
        }
        if !sends_json(req) {
            return no_store(
                415,
                &json!({ "error": "content-type must be application/json" }),
            );
        }
        let body = match read_body_limited(req.body_slice(), SETUP_IMPORT_BODY_LIMIT_BYTES) {
            Ok(b) => b,
            Err(Answer::Json(status, raw)) => {
                return Answer::Bytes {
                    status,
                    headers: vec![
                        ("cache-control".to_owned(), "no-store".to_owned()),
                        ("content-type".to_owned(), "application/json".to_owned()),
                    ],
                    body: raw.into_bytes(),
                };
            }
            Err(other) => return other,
        };
        let Some((want_skills, want_tools)) = parse_setup_import_request(&body) else {
            return no_store(400, &json!({ "error": "Choose skills, tools or both." }));
        };
        no_store(
            200,
            &self.apply_setup_import(&machine, want_skills, want_tools),
        )
    }

    fn handle_setup_import_grok(&self, req: &Incoming<'_>) -> Answer {
        if req.method != "GET" {
            return refuse(405, "method not allowed");
        }
        if !self.setup_import_local_allowed(req) {
            return refuse(403, LOCAL_ONLY);
        }
        let machine = self.setup_machine();
        no_store(200, &look_for_grok_bot(&machine))
    }

    fn handle_setup_import_grok_connector(&self, req: &Incoming<'_>) -> Answer {
        if !matches!(req.method, "GET" | "POST" | "DELETE") {
            return refuse(405, "method not allowed");
        }
        if !self.setup_import_local_allowed(req) {
            return refuse(403, LOCAL_ONLY);
        }
        if req.method == "POST" && !sends_json(req) {
            return no_store(
                415,
                &json!({ "error": "content-type must be application/json" }),
            );
        }
        let after_raw = param(req.query, "after");
        if let Some(raw) = after_raw.as_deref()
            && parse_js_safe_nonneg_int(raw).is_none()
        {
            return no_store(400, &json!({ "error": "after must be a number" }));
        }
        let available = {
            let env = self.app_config().env().clone();
            resolve_cloudflared_binary(&env).is_some()
        };
        if req.method == "POST" && available {
            return Answer::NotPorted(
                "Grok Bot Cloudflare quick tunnel connector (cloudflared)".to_owned(),
            );
        }
        no_store(200, &json!({ "available": available, "arrived": [] }))
    }

    fn handle_setup_import_grok_history(&self, req: &Incoming<'_>) -> Answer {
        if req.method != "POST" {
            return refuse(405, "method not allowed");
        }
        if !self.setup_import_local_allowed(req) {
            return refuse(403, LOCAL_ONLY);
        }
        if !sends_json(req) {
            return no_store(
                415,
                &json!({ "error": "content-type must be application/json" }),
            );
        }
        let body = match read_body_limited(req.body_slice(), SETUP_IMPORT_BODY_LIMIT_BYTES) {
            Ok(b) => b,
            Err(Answer::Json(status, raw)) => {
                return Answer::Bytes {
                    status,
                    headers: vec![
                        ("cache-control".to_owned(), "no-store".to_owned()),
                        ("content-type".to_owned(), "application/json".to_owned()),
                    ],
                    body: raw.into_bytes(),
                };
            }
            Err(other) => return other,
        };
        let Some((bot_id, grok_name)) = parse_grok_history_request(&body) else {
            return no_store(400, &json!({ "error": "Name the bot and its Grok Bot." }));
        };
        let machine = self.setup_machine();
        match self.import_grok_history(&machine, &bot_id, &grok_name) {
            Ok(Some(answer)) => no_store(200, &answer),
            Ok(None) => no_store(404, &json!({ "error": "bot not found" })),
            Err(err) => failed(err),
        }
    }

    fn detect_setup(&self, machine: &SetupMachine) -> Value {
        let index: HashMap<String, ImportedSkillEntry> =
            read_imported_skills(self.data_dir()).into_iter().collect();
        let skills: Vec<Value> = find_skills(machine)
            .into_iter()
            .filter(|skill| fresh_skill(self.data_dir(), skill, index.get(&skill.name)))
            .map(|skill| json!({ "name": skill.name, "source": skill.source }))
            .collect();

        let current = self.mcp_servers_raw().unwrap_or_default();
        let tools: Vec<Value> = if mcp_shared_server_room(&current) > 0 {
            find_tools(machine, &current, self.claude_user_mcp_enabled())
                .fresh
                .into_iter()
                .map(|tool| json!({ "name": tool.name, "source": tool.source }))
                .collect()
        } else {
            Vec::new()
        };
        json!({ "skills": skills, "tools": tools })
    }

    fn apply_setup_import(
        &self,
        machine: &SetupMachine,
        want_skills: bool,
        want_tools: bool,
    ) -> Value {
        let mut out = Map::new();
        if want_skills {
            out.insert("skills".into(), import_skills(self.data_dir(), machine));
        }
        if want_tools {
            out.insert("tools".into(), self.import_tools(machine));
        }
        Value::Object(out)
    }

    fn import_tools(&self, machine: &SetupMachine) -> Value {
        let in_place = self.claude_user_mcp_enabled();
        let Some(_busy) = mcp_hold() else {
            let current = self.mcp_servers_raw().unwrap_or_default();
            let skipped: Vec<Value> = find_tools(machine, &current, in_place)
                .fresh
                .into_iter()
                .map(|t| json!({ "name": t.name, "reason": "busy" }))
                .collect();
            return json!({ "added": [], "present": [], "skipped": skipped });
        };
        let current = self.mcp_servers_raw().unwrap_or_default();
        let found = find_tools(machine, &current, in_place);
        let room = mcp_shared_server_room(&current);
        let (adding, over_limit) = if found.fresh.len() > room {
            (&found.fresh[..room], &found.fresh[room..])
        } else {
            (found.fresh.as_slice(), &[][..])
        };
        let mut saved = true;
        if !adding.is_empty() {
            let mut next = current;
            for tool in adding {
                let mut srv = tool.server.clone();
                srv.enabled = false;
                next.push((tool.name.clone(), srv.to_js()));
            }
            if crate::usage_caps::save_config_key(
                self.data_dir(),
                "mcpServers",
                Js::Obj(next).to_value(),
            )
            .is_ok()
            {
                self.announce_mcp();
            } else {
                saved = false;
            }
        }
        let added: Vec<&str> = if saved {
            adding.iter().map(|t| t.name.as_str()).collect()
        } else {
            Vec::new()
        };
        let present: Vec<&str> = found.present.iter().map(|t| t.name.as_str()).collect();
        let mut skipped = Vec::new();
        if !saved {
            for t in adding {
                skipped.push(json!({ "name": t.name, "reason": "failed" }));
            }
        }
        for t in over_limit {
            skipped.push(json!({ "name": t.name, "reason": "limit" }));
        }
        for t in &found.conflicts {
            skipped.push(json!({ "name": t.name, "reason": "conflict" }));
        }
        json!({ "added": added, "present": present, "skipped": skipped })
    }

    fn import_grok_history(
        &self,
        machine: &SetupMachine,
        bot_id: &str,
        grok_name: &str,
    ) -> Result<Option<Value>, String> {
        let mut store = self.store();
        let Some(bot) = store.bot(bot_id).cloned() else {
            return Ok(None);
        };
        let earlier_thread = bot
            .get("tasks")
            .and_then(Value::as_array)
            .and_then(|tasks| {
                tasks.iter().find_map(|t| {
                    let map = t.as_object()?;
                    (get_str(map, "title") == Some(GROK_HISTORY_TITLE))
                        .then(|| get_str(map, "threadId").map(str::to_owned))
                        .flatten()
                })
            });
        if let Some(ref tid) = earlier_thread {
            let kept = store.messages_for(tid)?.len();
            if kept > 0 {
                return Ok(Some(json!({ "messages": kept })));
            }
        }
        let entries = match read_grok_chat(machine, grok_name) {
            GrokChat::Entries(entries) => entries,
            GrokChat::Reason(reason) => return Ok(Some(json!({ "reason": reason }))),
        };
        let messages = grok_chat_messages(&entries);
        if messages.is_empty() {
            return Ok(Some(json!({ "reason": "empty" })));
        }
        let thread_id = match earlier_thread {
            Some(tid) => tid,
            None => {
                let Some(task) = store.create_task(bot_id, Some(GROK_HISTORY_TITLE), true, None)?
                else {
                    return Ok(None);
                };
                let Some(tid) = get_str(&task, "threadId") else {
                    return Ok(None);
                };
                tid.to_owned()
            }
        };
        let active_leaf = messages
            .last()
            .and_then(|m| get_str(m, "id"))
            .map(str::to_owned);
        store.import_transcript(&thread_id, &messages, active_leaf.as_deref())?;
        Ok(Some(json!({ "messages": messages.len() })))
    }
}

fn parse_setup_import_request(body: &Value) -> Option<(bool, bool)> {
    let map = body.as_object()?;
    for key in map.keys() {
        if !matches!(key.as_str(), "skills" | "tools") {
            return None;
        }
    }
    let skills = match map.get("skills") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return None,
    };
    let tools = match map.get("tools") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return None,
    };
    if !skills && !tools {
        return None;
    }
    Some((skills, tools))
}

fn parse_grok_history_request(body: &Value) -> Option<(String, String)> {
    let map = body.as_object()?;
    if map.len() != 2 {
        return None;
    }
    let bot_id = map.get("botId")?.as_str()?;
    let grok_name = trim(map.get("grokName")?.as_str()?);
    if !(1..=200).contains(&utf16_len(bot_id)) || !(1..=500).contains(&utf16_len(grok_name)) {
        return None;
    }
    Some((bot_id.to_owned(), grok_name.to_owned()))
}

fn parse_js_safe_nonneg_int(raw: &str) -> Option<u64> {
    let trimmed = trim(raw);
    if trimmed.is_empty() {
        return Some(0);
    }
    let n: f64 = trimmed.parse().ok()?;
    if !n.is_finite() || n.fract() != 0.0 || n < 0.0 || n > 9_007_199_254_740_991.0 {
        return None;
    }
    Some(n as u64)
}

fn resolve_cloudflared_binary(env: &HashMap<String, String>) -> Option<PathBuf> {
    let executable = if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    if let Some(override_path) = env
        .get("OMB_CLOUDFLARED_PATH")
        .map(|s| trim(s))
        .filter(|s| !s.is_empty())
    {
        let p = PathBuf::from(override_path);
        return (p.is_absolute() && p.exists()).then_some(p);
    }
    let path_value = env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
        .map(|(_, v)| v.as_str())?;
    let sep = if cfg!(windows) { ';' } else { ':' };
    for dir in path_value.split(sep) {
        if dir.is_empty() {
            continue;
        }
        let d = Path::new(dir);
        if !d.is_absolute() {
            continue;
        }
        let candidate = d.join(executable);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Local skill & MCP tool scanning (`server/setup-import.ts`)
// ---------------------------------------------------------------------------

struct SkillRootSpec {
    source: &'static str,
    root: PathBuf,
    label: String,
    nested: bool,
    bundled: Option<PathBuf>,
}

enum ToolFormat {
    ClaudeJson,
    Json,
    Toml,
    Yaml,
}

struct ToolSourceSpec {
    source: &'static str,
    path: PathBuf,
    format: ToolFormat,
    max: usize,
    key: &'static str,
}

struct SetupPaths {
    codex_home: PathBuf,
    hermes_home: PathBuf,
    openclaw_home: PathBuf,
    skills: Vec<SkillRootSpec>,
    tools: Vec<ToolSourceSpec>,
}

fn abs_env(env: &HashMap<String, String>, key: &str) -> Option<PathBuf> {
    let val = env.get(key)?;
    let p = Path::new(val);
    p.is_absolute().then(|| p.to_path_buf())
}

fn setup_paths(machine: &SetupMachine) -> SetupPaths {
    let home = &machine.home;
    let codex_home = abs_env(&machine.env, "CODEX_HOME").unwrap_or_else(|| home.join(".codex"));
    let desktop = if machine.platform == "darwin" {
        home.join("Library")
            .join("Application Support")
            .join("Claude")
    } else if machine.platform == "win32" {
        abs_env(&machine.env, "APPDATA")
            .unwrap_or_else(|| home.join("AppData").join("Roaming"))
            .join("Claude")
    } else {
        home.join(".config").join("Claude")
    };
    let codex_label = if codex_home == home.join(".codex") {
        "~/.codex/skills".to_owned()
    } else {
        "$CODEX_HOME/skills".to_owned()
    };
    let hermes_default = if machine.platform == "win32" {
        abs_env(&machine.env, "LOCALAPPDATA")
            .unwrap_or_else(|| home.join("AppData").join("Local"))
            .join("hermes")
    } else {
        home.join(".hermes")
    };
    let hermes_home =
        abs_env(&machine.env, "HERMES_HOME").unwrap_or_else(|| hermes_default.clone());
    let hermes_label = if hermes_home == home.join(".hermes") {
        "~/.hermes/skills".to_owned()
    } else if hermes_home == hermes_default {
        "%LOCALAPPDATA%/hermes/skills".to_owned()
    } else {
        "$HERMES_HOME/skills".to_owned()
    };
    let openclaw_home =
        abs_env(&machine.env, "OPENCLAW_STATE_DIR").unwrap_or_else(|| home.join(".openclaw"));
    let openclaw_label = if openclaw_home == home.join(".openclaw") {
        "~/.openclaw".to_owned()
    } else {
        "$OPENCLAW_STATE_DIR".to_owned()
    };
    let skills = vec![
        SkillRootSpec {
            source: "claudeCode",
            root: home.join(".claude").join("skills"),
            label: "~/.claude/skills".to_owned(),
            nested: false,
            bundled: None,
        },
        SkillRootSpec {
            source: "codex",
            root: codex_home.join("skills"),
            label: codex_label,
            nested: false,
            bundled: None,
        },
        SkillRootSpec {
            source: "hermes",
            root: hermes_home.join("skills"),
            label: hermes_label,
            nested: true,
            bundled: Some(hermes_home.join("skills").join(".bundled_manifest")),
        },
        SkillRootSpec {
            source: "openclaw",
            root: openclaw_home.join("skills"),
            label: format!("{openclaw_label}/skills"),
            nested: true,
            bundled: None,
        },
        SkillRootSpec {
            source: "openclaw",
            root: openclaw_home.join("workspace").join("skills"),
            label: format!("{openclaw_label}/workspace/skills"),
            nested: true,
            bundled: None,
        },
    ];
    let tools = vec![
        ToolSourceSpec {
            source: "claudeCode",
            path: home.join(".claude.json"),
            format: ToolFormat::ClaudeJson,
            max: CLAUDE_JSON_MAX_BYTES,
            key: "mcpServers",
        },
        ToolSourceSpec {
            source: "claudeDesktop",
            path: desktop.join("claude_desktop_config.json"),
            format: ToolFormat::Json,
            max: CONFIG_MAX_BYTES,
            key: "mcpServers",
        },
        ToolSourceSpec {
            source: "cursor",
            path: home.join(".cursor").join("mcp.json"),
            format: ToolFormat::Json,
            max: CONFIG_MAX_BYTES,
            key: "mcpServers",
        },
        ToolSourceSpec {
            source: "codex",
            path: codex_home.join("config.toml"),
            format: ToolFormat::Toml,
            max: CONFIG_MAX_BYTES,
            key: "mcp_servers",
        },
        ToolSourceSpec {
            source: "gemini",
            path: home.join(".gemini").join("settings.json"),
            format: ToolFormat::Json,
            max: CONFIG_MAX_BYTES,
            key: "mcpServers",
        },
        ToolSourceSpec {
            source: "hermes",
            path: hermes_home.join("config.yaml"),
            format: ToolFormat::Yaml,
            max: CONFIG_MAX_BYTES,
            key: "mcp_servers",
        },
        ToolSourceSpec {
            source: "openclaw",
            path: abs_env(&machine.env, "OPENCLAW_CONFIG_PATH")
                .unwrap_or_else(|| openclaw_home.join("openclaw.json")),
            format: ToolFormat::Json,
            max: CONFIG_MAX_BYTES,
            key: "mcp.servers",
        },
    ];
    SetupPaths {
        codex_home,
        hermes_home,
        openclaw_home,
        skills,
        tools,
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn within(base: &Path, target: &Path) -> bool {
    target.strip_prefix(base).is_ok()
}

fn is_guarded_home_folder(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "desktop" | "documents" | "downloads" | "library" | "movies" | "music" | "pictures"
    )
}

fn locate_path(
    homes: &[PathBuf],
    darwin: bool,
    path: &Path,
) -> Option<(PathBuf, std::fs::Metadata)> {
    let mut current = normalize_lexical(path);
    for _ in 0..=MAX_LINK_HOPS {
        let home = homes.iter().find(|h| within(h, &current))?.clone();
        let rel = current.strip_prefix(&home).ok()?;
        let parts: Vec<String> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        if darwin && parts.first().is_some_and(|p| is_guarded_home_folder(p)) {
            return None;
        }
        let mut at = home.clone();
        let mut info = std::fs::symlink_metadata(&home).ok()?;
        let mut next: Option<PathBuf> = None;
        for (idx, part) in parts.iter().enumerate() {
            at.push(part);
            info = std::fs::symlink_metadata(&at).ok()?;
            if info.file_type().is_symlink() {
                let target = std::fs::read_link(&at).ok()?;
                let mut resolved = if target.is_absolute() {
                    target
                } else {
                    at.parent().unwrap_or(Path::new("/")).join(target)
                };
                for tail in &parts[idx + 1..] {
                    resolved.push(tail);
                }
                next = Some(normalize_lexical(&resolved));
                break;
            }
        }
        match next {
            None => return Some((at, info)),
            Some(n) => current = n,
        }
    }
    None
}

fn read_regular_limited(path: &Path, max: usize, follow: bool, one_link: bool) -> Option<Vec<u8>> {
    use std::io::Read;
    let meta = if follow {
        std::fs::metadata(path).ok()?
    } else {
        std::fs::symlink_metadata(path).ok()?
    };
    if !meta.file_type().is_file() || meta.len() as usize > max {
        return None;
    }
    #[cfg(unix)]
    if one_link {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return None;
        }
    }
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut flags = libc_o_nonblock();
        if !follow {
            flags |= libc_o_nofollow();
        }
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)
            .ok()?
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(path).ok()?;

    let opened = file.metadata().ok()?;
    if !opened.file_type().is_file() || opened.len() as usize > max {
        return None;
    }
    #[cfg(unix)]
    if one_link {
        use std::os::unix::fs::MetadataExt;
        if opened.nlink() > 1 {
            return None;
        }
    }
    let mut buf = Vec::with_capacity(opened.len() as usize);
    let mut reader = file.take((max + 1) as u64);
    reader.read_to_end(&mut buf).ok()?;
    if buf.len() > max {
        return None;
    }
    Some(buf)
}

#[cfg(target_os = "macos")]
const fn libc_o_nofollow() -> i32 {
    0x0100
}
#[cfg(all(unix, not(target_os = "macos")))]
const fn libc_o_nofollow() -> i32 {
    0x20000
}
#[cfg(target_os = "macos")]
const fn libc_o_nonblock() -> i32 {
    0x0004
}
#[cfg(all(unix, not(target_os = "macos")))]
const fn libc_o_nonblock() -> i32 {
    0x0800
}

fn decode_utf8_no_nul(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    if text.contains('\0') {
        None
    } else {
        Some(text.to_owned())
    }
}

struct Places {
    homes: Vec<PathBuf>,
    darwin: bool,
    tool_homes: Vec<PathBuf>,
    roots: HashMap<PathBuf, PathBuf>,
    skill_roots: Vec<PathBuf>,
}

fn places_for(machine: &SetupMachine, paths: &SetupPaths) -> Places {
    let home = normalize_lexical(&machine.home);
    let mut homes = vec![home.clone()];
    if let Ok(real) = std::fs::canonicalize(&home)
        && real != home
    {
        homes.push(real);
    }
    let darwin = machine.platform == "darwin";
    let forms = |p: &Path| -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(rel) = p.strip_prefix(&home) {
            for h in &homes {
                let candidate = normalize_lexical(&h.join(rel));
                if !out.contains(&candidate) {
                    out.push(candidate);
                }
            }
        } else {
            out.push(normalize_lexical(p));
        }
        if let Some((found, _)) = locate_path(&homes, darwin, p)
            && !out.contains(&found)
        {
            out.push(found);
        }
        out
    };
    let mut tool_homes = Vec::new();
    for th in [
        home.join(".claude"),
        paths.codex_home.clone(),
        home.join(".gemini"),
        home.join(".cursor"),
        paths.hermes_home.clone(),
        paths.openclaw_home.clone(),
    ] {
        tool_homes.extend(forms(&th));
    }
    let mut roots = HashMap::new();
    for spec in &paths.skills {
        if let Some((real, info)) = locate_path(&homes, darwin, &spec.root)
            && info.file_type().is_dir()
            && !homes.iter().any(|h| within(&real, h))
            && !tool_homes.iter().any(|t| within(&real, t))
        {
            roots.insert(spec.root.clone(), real);
        }
    }
    let mut skill_roots = Vec::new();
    for k in roots.keys() {
        skill_roots.extend(forms(k));
    }
    Places {
        homes,
        darwin,
        tool_homes,
        roots,
        skill_roots,
    }
}

fn skill_folder_allowed(places: &Places, real: &Path) -> bool {
    if places.homes.iter().any(|h| within(real, h)) || places.skill_roots.iter().any(|r| r == real)
    {
        return false;
    }
    !places.tool_homes.iter().any(|t| within(t, real))
        || places.skill_roots.iter().any(|r| within(r, real))
}

struct FoundSkill {
    name: String,
    source: &'static str,
    description: String,
    license: Option<String>,
    compatibility: Option<String>,
    folder: PathBuf,
    root: PathBuf,
    origin: PathBuf,
    label: String,
    text: String,
    sha256: String,
}

fn bundled_skill_names(manifest: &Path) -> HashSet<String> {
    let Some(bytes) = read_regular_limited(manifest, MANIFEST_MAX_BYTES, false, false) else {
        return HashSet::new();
    };
    let Some(text) = decode_utf8_no_nul(&bytes) else {
        return HashSet::new();
    };
    text.lines()
        .filter_map(|line| {
            let name = line.split(':').next()?.trim();
            (!name.is_empty()).then(|| name.to_owned())
        })
        .collect()
}

fn sorted_non_dot_entries(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (!name.starts_with('.')).then_some(name)
        })
        .collect();
    names.sort();
    names
}

fn find_skills(machine: &SetupMachine) -> Vec<FoundSkill> {
    let paths = setup_paths(machine);
    let places = places_for(machine, &paths);
    let mut found = Vec::new();
    let mut names = HashSet::new();

    for spec in &paths.skills {
        let Some(real_root) = places.roots.get(&spec.root).cloned() else {
            continue;
        };
        let shipped = spec
            .bundled
            .as_deref()
            .map(bundled_skill_names)
            .unwrap_or_default();
        let mut budget = MAX_SKILL_FOLDERS;
        let mut queue: Vec<(PathBuf, bool)> = sorted_non_dot_entries(&real_root)
            .into_iter()
            .map(|f| (PathBuf::from(f), spec.nested))
            .collect();
        queue.reverse();
        while let Some((rel_folder, deeper)) = queue.pop() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            let Some((dir_path, info)) =
                locate_path(&places.homes, places.darwin, &real_root.join(&rel_folder))
            else {
                continue;
            };
            if !info.file_type().is_dir() || !skill_folder_allowed(&places, &dir_path) {
                continue;
            }
            let skill_md = dir_path.join("SKILL.md");
            if let Some(bytes) = read_regular_limited(&skill_md, SKILL_FILE_MAX_BYTES, false, false)
            {
                let Some(text) = decode_utf8_no_nul(&bytes) else {
                    continue;
                };
                let Ok(parsed) = parse_skill_md(&text) else {
                    continue;
                };
                if names.contains(&parsed.name) || shipped.contains(&parsed.name) {
                    continue;
                }
                names.insert(parsed.name.clone());
                let rel_slash = rel_folder.to_string_lossy().replace('\\', "/");
                let sha = sha256_hex(text.as_bytes());
                found.push(FoundSkill {
                    name: parsed.name,
                    source: spec.source,
                    description: parsed.description,
                    license: parsed.license,
                    compatibility: parsed.compatibility,
                    folder: dir_path,
                    root: spec.root.clone(),
                    origin: spec.root.join(&rel_folder),
                    label: format!("{}/{rel_slash}", spec.label),
                    text,
                    sha256: sha,
                });
            } else if deeper {
                let mut inner = sorted_non_dot_entries(&dir_path);
                inner.reverse();
                for sub in inner {
                    queue.push((rel_folder.join(sub), false));
                }
            }
        }
    }
    found
}

fn secret_name(name: &str) -> bool {
    static SECRET_FOLDERS: OnceLock<Regex> = OnceLock::new();
    static KEY_STORES: OnceLock<Regex> = OnceLock::new();
    static SECRET_WORDS: OnceLock<Regex> = OnceLock::new();
    let folders = SECRET_FOLDERS.get_or_init(|| {
        Regex::new(r"^(?:secrets?|credentials?|sessions?|cookies?|tokens?|keys?|private[-_]?keys?|service[-_]?accounts?)$")
            .expect("secret folders regex")
    });
    let key_stores = KEY_STORES.get_or_init(|| {
        Regex::new(r"\.(?:pem|key|p12|pfx|jks|keystore|kdbx|ppk|keychain|keychain-db|sqlite3?|db|env)$|^id_(?:rsa|dsa|ecdsa|ed25519)")
            .expect("key stores regex")
    });
    let words = SECRET_WORDS.get_or_init(|| {
        Regex::new(r"(?:^|[^a-z])(?:o?auth|tokens?|sessions?|cookies?|passw\w*|secrets?|credentials?|api[-_]?keys?|keys?|bearer|storage[-_]?state|service[-_]?accounts?|private[-_]?keys?)(?:[^a-z]|$)")
            .expect("secret words regex")
    });
    let lower = name.to_ascii_lowercase();
    if folders.is_match(&lower) || key_stores.is_match(&lower) {
        return true;
    }
    if let Some(dot) = lower.rfind('.')
        && dot > 0
    {
        let ext = &lower[dot + 1..];
        let is_data = matches!(
            ext,
            "json"
                | "jsonc"
                | "jsonl"
                | "yaml"
                | "yml"
                | "toml"
                | "ini"
                | "cfg"
                | "conf"
                | "txt"
                | "text"
                | "csv"
                | "tsv"
                | "xml"
        );
        if is_data && words.is_match(&lower[..dot]) {
            return true;
        }
    }
    false
}

fn is_text_skill_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if let Some(dot) = lower.rfind('.')
        && dot > 0
    {
        return matches!(
            &lower[dot + 1..],
            "md" | "markdown"
                | "mdx"
                | "txt"
                | "text"
                | "rst"
                | "adoc"
                | "py"
                | "js"
                | "mjs"
                | "cjs"
                | "ts"
                | "tsx"
                | "jsx"
                | "sh"
                | "bash"
                | "zsh"
                | "fish"
                | "ps1"
                | "bat"
                | "cmd"
                | "rb"
                | "go"
                | "rs"
                | "java"
                | "kt"
                | "kts"
                | "swift"
                | "php"
                | "pl"
                | "lua"
                | "r"
                | "sql"
                | "json"
                | "jsonc"
                | "jsonl"
                | "yaml"
                | "yml"
                | "toml"
                | "ini"
                | "cfg"
                | "conf"
                | "csv"
                | "tsv"
                | "xml"
                | "xsd"
                | "xsl"
                | "xslt"
                | "html"
                | "htm"
                | "css"
                | "scss"
                | "svg"
                | "tex"
                | "j2"
                | "jinja"
                | "jinja2"
                | "tmpl"
                | "tpl"
                | "template"
                | "hbs"
                | "mustache"
                | "graphql"
                | "gql"
                | "proto"
                | "c"
                | "h"
                | "cc"
                | "cpp"
                | "hpp"
                | "cs"
                | "vue"
                | "svelte"
                | "dart"
                | "scala"
                | "ex"
                | "exs"
                | "hs"
                | "clj"
                | "el"
                | "vim"
        );
    }
    matches!(
        lower.as_str(),
        "makefile"
            | "dockerfile"
            | "license"
            | "readme"
            | "notice"
            | "gemfile"
            | "procfile"
            | "justfile"
    )
}

struct SkillCopyFile {
    path: String,
    content: String,
    executable: bool,
}

fn collect_skill_files(dir: &Path, total_budget: &mut usize) -> (Vec<SkillCopyFile>, usize) {
    let mut files = Vec::new();
    let mut left_out = 0usize;
    let mut skill_bytes = 0usize;
    fn walk(
        folder: &Path,
        rel: &str,
        depth: usize,
        files: &mut Vec<SkillCopyFile>,
        left_out: &mut usize,
        skill_bytes: &mut usize,
        total_budget: &mut usize,
    ) {
        for name in sorted_non_dot_entries(folder) {
            if secret_name(&name) {
                *left_out += 1;
                continue;
            }
            if rel.is_empty() && name.eq_ignore_ascii_case("skill.md") {
                continue;
            }
            let path = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let full = folder.join(&name);
            let Ok(info) = std::fs::symlink_metadata(&full) else {
                continue;
            };
            #[cfg(unix)]
            let multi_link = {
                use std::os::unix::fs::MetadataExt;
                info.file_type().is_file() && info.nlink() > 1
            };
            #[cfg(not(unix))]
            let multi_link = false;
            if info.file_type().is_symlink() || multi_link {
                *left_out += 1;
            } else if info.file_type().is_dir() {
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "node_modules" | "__pycache__" | "venv"
                ) {
                    continue;
                }
                if depth >= SKILL_COPY_DEPTH {
                    *left_out += 1;
                } else {
                    walk(
                        &full,
                        &path,
                        depth + 1,
                        files,
                        left_out,
                        skill_bytes,
                        total_budget,
                    );
                }
            } else if info.file_type().is_file() {
                let sz = info.len() as usize;
                let fits = is_text_skill_file(&name)
                    && sz <= SKILL_COPY_FILE_BYTES
                    && files.len() < SKILL_COPY_SKILL_FILES
                    && *skill_bytes + sz <= SKILL_COPY_SKILL_BYTES
                    && *total_budget + sz <= SKILL_COPY_TOTAL_BYTES;
                let raw = if fits {
                    read_regular_limited(&full, SKILL_COPY_FILE_BYTES, false, true)
                } else {
                    None
                };
                let content = raw.as_deref().and_then(decode_utf8_no_nul);
                let Some(content) = content else {
                    *left_out += 1;
                    continue;
                };
                if holds_credential(&content) {
                    *left_out += 1;
                    continue;
                }
                let executable = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        (info.permissions().mode() & 0o111) != 0
                    }
                    #[cfg(not(unix))]
                    {
                        false
                    }
                };
                let len = raw.as_ref().map_or(0, Vec::len);
                files.push(SkillCopyFile {
                    path,
                    content,
                    executable,
                });
                *skill_bytes += len;
                *total_budget += len;
            }
        }
    }
    walk(
        dir,
        "",
        0,
        &mut files,
        &mut left_out,
        &mut skill_bytes,
        total_budget,
    );
    (files, left_out)
}

fn scan_skill_folder_warnings(skill_md: &str, files: &[SkillCopyFile]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for w in scan_skill_text(skill_md) {
        if seen.insert(w.clone()) {
            unique.push(w);
        }
    }
    for file in files {
        for w in scan_skill_text(&file.content) {
            let prefixed = format!("{}: {w}", file.path);
            if seen.insert(prefixed.clone()) {
                unique.push(prefixed);
            }
        }
    }
    if unique.len() > MAX_WARNINGS {
        let extra = unique.len() - MAX_WARNINGS;
        unique.truncate(MAX_WARNINGS);
        unique.push(format!("{extra} more warnings in its files"));
    }
    unique
}

fn already_here(data_dir: &Path, skill: &FoundSkill, held: Option<&ImportedSkillEntry>) -> bool {
    let Some(entry) = held else {
        return false;
    };
    entry.origin == skill.origin.to_string_lossy()
        && entry.sha256 == skill.sha256
        && imported_skill_intact(data_dir, &skill.name, entry)
}

fn fresh_skill(data_dir: &Path, skill: &FoundSkill, held: Option<&ImportedSkillEntry>) -> bool {
    match held {
        None => true,
        Some(entry) => {
            entry.origin == skill.origin.to_string_lossy() && !already_here(data_dir, skill, held)
        }
    }
}

fn write_staged_skill(
    folder: &Path,
    skill_md: &str,
    files: &[SkillCopyFile],
) -> Result<usize, String> {
    let mut left_out = 0usize;
    create_dir_700(folder)?;
    write_readonly_new(&folder.join("SKILL.md"), skill_md.as_bytes(), false)?;
    for file in files {
        let parts: Vec<&str> = file.path.split('/').collect();
        if parts.is_empty() {
            left_out += 1;
            continue;
        }
        let mut at = folder.to_path_buf();
        let mut placed = true;
        for part in &parts[..parts.len() - 1] {
            at.push(part);
            match std::fs::symlink_metadata(&at) {
                Err(_) => {
                    if create_dir_700(&at).is_err() {
                        placed = false;
                        break;
                    }
                }
                Ok(meta) if meta.file_type().is_dir() => {}
                Ok(_) => {
                    placed = false;
                    break;
                }
            }
        }
        if placed {
            let target = at.join(parts[parts.len() - 1]);
            if write_readonly_new(&target, file.content.as_bytes(), file.executable).is_err() {
                placed = false;
            }
        }
        if !placed {
            left_out += 1;
        }
    }
    Ok(left_out)
}

fn create_dir_700(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|e| e.to_string())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path).map_err(|e| e.to_string())
    }
}

fn write_readonly_new(path: &Path, bytes: &[u8], executable: bool) -> Result<(), String> {
    use std::io::Write;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mode = if executable { 0o500 } else { 0o400 };
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(mode)
            .open(path)
            .map_err(|e| e.to_string())?;
        f.write_all(bytes).map_err(|e| e.to_string())
    }
    #[cfg(not(unix))]
    {
        let _ = executable;
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        f.write_all(bytes).map_err(|e| e.to_string())
    }
}

fn write_imported_skills_index(
    data_dir: &Path,
    index: &BTreeMap<String, ImportedSkillEntry>,
) -> Result<(), String> {
    let dir = data_dir.join("skill-state");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut map = Map::new();
    for (name, e) in index {
        let mut row = Map::new();
        row.insert("description".into(), json!(e.description));
        row.insert("source".into(), json!(e.source));
        row.insert("root".into(), json!(e.root));
        row.insert("origin".into(), json!(e.origin));
        row.insert("label".into(), json!(e.label));
        row.insert("sha256".into(), json!(e.sha256));
        row.insert("filesSha256".into(), json!(e.files_sha256));
        row.insert("importedAt".into(), json!(e.imported_at));
        row.insert("warnings".into(), json!(e.warnings));
        if let Some(lic) = &e.license {
            row.insert("license".into(), json!(lic));
        }
        if let Some(compat) = &e.compatibility {
            row.insert("compatibility".into(), json!(compat));
        }
        map.insert(name.clone(), Value::Object(row));
    }
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(&Value::Object(map)).map_err(|e| e.to_string())?
    );
    let path = dir.join("imported-skills.json");
    let tmp = dir.join(format!(".imported-skills.{}.tmp", uuid::Uuid::new_v4()));
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, body.as_bytes()).map_err(|e| e.to_string())?;
    }
    if let Err(err) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    Ok(())
}

fn now_iso_utc() -> String {
    let ts = jiff::Timestamp::now();
    let dt = ts.to_zoned(jiff::tz::TimeZone::UTC);
    let subsec_ms = (dt.subsec_nanosecond() / 1_000_000).clamp(0, 999);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        subsec_ms
    )
}

fn import_skills(data_dir: &Path, machine: &SetupMachine) -> Value {
    let mut index: BTreeMap<String, ImportedSkillEntry> =
        read_imported_skills(data_dir).into_iter().collect();
    let mut total_budget = 0usize;
    let mut added = Vec::new();
    let mut present = Vec::new();
    let mut skipped = Vec::new();
    let mut files_left_out = 0usize;
    let mut review = Vec::new();

    let skills_root = data_dir.join("imported-skills");
    let _ = std::fs::create_dir_all(&skills_root);
    let staging = skills_root.join(".staging");
    let _ = std::fs::remove_dir_all(&staging);
    let _ = create_dir_700(&staging);

    let mut any_stored = false;
    for skill in find_skills(machine) {
        let held = index.get(&skill.name);
        if already_here(data_dir, &skill, held) {
            present.push(skill.name);
            continue;
        }
        if let Some(entry) = held
            && entry.origin != skill.origin.to_string_lossy()
        {
            skipped.push(json!({ "name": skill.name, "reason": "conflict" }));
            continue;
        }
        let (copy_files, copy_left_out) = collect_skill_files(&skill.folder, &mut total_budget);
        files_left_out += copy_left_out;
        let warnings = scan_skill_folder_warnings(&skill.text, &copy_files);
        let flagged = !warnings.is_empty();

        if !is_skill_name(&skill.name) {
            skipped.push(json!({ "name": skill.name, "reason": "failed" }));
            continue;
        }
        let staged = staging.join(uuid::Uuid::new_v4().to_string());
        let stored_ok = (|| -> Result<usize, String> {
            let write_left = write_staged_skill(&staged, &skill.text, &copy_files)?;
            let digest = imported_folder_digest(&staged)
                .ok_or_else(|| "the staged copy could not be read back".to_owned())?;
            let target = skills_root.join(&skill.name);
            if std::fs::symlink_metadata(&target).is_ok() {
                let aside = staging.join(format!("{}-replaced", uuid::Uuid::new_v4()));
                std::fs::rename(&target, &aside).map_err(|e| e.to_string())?;
            }
            std::fs::rename(&staged, &target).map_err(|e| e.to_string())?;
            index.insert(
                skill.name.clone(),
                ImportedSkillEntry {
                    description: skill.description.clone(),
                    source: skill.source.to_owned(),
                    root: skill.root.to_string_lossy().into_owned(),
                    origin: skill.origin.to_string_lossy().into_owned(),
                    label: skill.label.clone(),
                    sha256: skill.sha256.clone(),
                    files_sha256: digest,
                    imported_at: now_iso_utc(),
                    warnings,
                    license: skill.license.clone(),
                    compatibility: skill.compatibility.clone(),
                },
            );
            Ok(write_left)
        })();
        match stored_ok {
            Ok(write_left) => {
                any_stored = true;
                files_left_out += write_left;
                if flagged {
                    review.push(skill.name.clone());
                }
                added.push(skill.name);
            }
            Err(_) => {
                skipped.push(json!({ "name": skill.name, "reason": "failed" }));
            }
        }
    }
    if any_stored {
        let _ = write_imported_skills_index(data_dir, &index);
    }
    let _ = std::fs::remove_dir_all(&staging);
    json!({
        "added": added,
        "present": present,
        "skipped": skipped,
        "filesLeftOut": files_left_out,
        "review": review,
    })
}

// ---------------------------------------------------------------------------
// MCP tool scanning & parsers (JSON/JSONC/claudeJson/TOML/YAML)
// ---------------------------------------------------------------------------

struct FoundTool {
    name: String,
    source: &'static str,
    server: Server,
    identity: String,
}

struct FoundTools {
    fresh: Vec<FoundTool>,
    present: Vec<FoundTool>,
    conflicts: Vec<FoundTool>,
}

fn mcp_shared_server_room(current: &[(String, Js)]) -> usize {
    let mut shared = 0usize;
    let mut by_bot: HashMap<&str, usize> = HashMap::new();
    for (_, raw) in current {
        let bot = match raw {
            Js::Obj(entries) => crate::zod::own(entries, "bot").and_then(Js::as_str),
            _ => None,
        };
        if let Some(b) = bot.filter(|b| !b.is_empty()) {
            *by_bot.entry(b).or_insert(0) += 1;
        } else {
            shared += 1;
        }
    }
    let most_own = by_bot.values().copied().max().unwrap_or(0);
    MAX_MCP_SERVERS.saturating_sub(shared + most_own)
}

fn server_identity(server: &Server) -> String {
    match &server.transport {
        registry::Transport::Stdio { command, args, .. } => {
            let mut list = Vec::with_capacity(1 + args.len());
            list.push(command.as_str());
            for a in args {
                list.push(a.as_str());
            }
            format!(
                "command {}",
                serde_json::to_string(&list).unwrap_or_default()
            )
        }
        registry::Transport::Remote { url, .. } => match url::Url::parse(url) {
            Ok(parsed) => format!("url {}", parsed.as_str()),
            Err(_) => format!("url {}", trim(url)),
        },
    }
}

fn skip_json_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut at = start + 1;
    while at < bytes.len() {
        if bytes[at] == b'"' {
            let mut slashes = 0usize;
            while at > slashes + 1 && bytes[at - 1 - slashes] == b'\\' {
                slashes += 1;
            }
            if slashes.is_multiple_of(2) {
                return Some(at + 1);
            }
        }
        at += 1;
    }
    None
}

fn skip_json_value(bytes: &[u8], start: usize) -> Option<usize> {
    if start >= bytes.len() {
        return None;
    }
    if bytes[start] == b'"' {
        return skip_json_string(bytes, start);
    }
    if bytes[start] != b'{' && bytes[start] != b'[' {
        let mut at = start;
        while at < bytes.len()
            && !matches!(bytes[at], b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']')
        {
            at += 1;
        }
        return (at > start).then_some(at);
    }
    let mut depth = 0usize;
    let mut at = start;
    while at < bytes.len() {
        match bytes[at] {
            b'"' => {
                at = skip_json_string(bytes, at)?;
                continue;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
        at += 1;
    }
    None
}

fn top_level_json_member(text: &str, name: &str) -> Option<Value> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bytes = text.as_bytes();
    let skip_ws = |mut at: usize| {
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        at
    };
    let mut at = skip_ws(0);
    if bytes.get(at) != Some(&b'{') {
        return None;
    }
    let mut found: Option<&str> = None;
    at = skip_ws(at + 1);
    if bytes.get(at) == Some(&b'}') {
        return None;
    }
    loop {
        if bytes.get(at) != Some(&b'"') {
            return None;
        }
        let key_end = skip_json_string(bytes, at)?;
        let key: String = serde_json::from_str(&text[at..key_end]).ok()?;
        at = skip_ws(key_end);
        if bytes.get(at) != Some(&b':') {
            return None;
        }
        at = skip_ws(at + 1);
        let val_end = skip_json_value(bytes, at)?;
        if key == name {
            found = Some(&text[at..val_end]);
        }
        at = skip_ws(val_end);
        if bytes.get(at) == Some(&b',') {
            at = skip_ws(at + 1);
            continue;
        }
        if bytes.get(at) != Some(&b'}') {
            return None;
        }
        return serde_json::from_str(found?).ok();
    }
}

fn without_json_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'"' {
            if let Some(end) = skip_json_string(bytes, at) {
                out.push_str(&text[at..end]);
                at = end;
            } else {
                out.push_str(&text[at..]);
                break;
            }
        } else if bytes[at] == b'/' && bytes.get(at + 1) == Some(&b'/') {
            while at < bytes.len() && bytes[at] != b'\n' {
                at += 1;
            }
        } else if bytes[at] == b'/' && bytes.get(at + 1) == Some(&b'*') {
            if let Some(rel) = text[at + 2..].find("*/") {
                at = at + 2 + rel + 2;
            } else {
                break;
            }
        } else {
            let ch = text[at..].chars().next().unwrap();
            out.push(ch);
            at += ch.len_utf8();
        }
    }
    out
}

fn without_trailing_commas(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'"' {
            if let Some(end) = skip_json_string(bytes, at) {
                out.push_str(&text[at..end]);
                at = end;
            } else {
                out.push_str(&text[at..]);
                break;
            }
        } else if bytes[at] == b',' {
            let mut next = at + 1;
            while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                next += 1;
            }
            if matches!(bytes.get(next), Some(b'}' | b']')) {
                at += 1;
                continue;
            }
            out.push(',');
            at += 1;
        } else {
            let ch = text[at..].chars().next().unwrap();
            out.push(ch);
            at += ch.len_utf8();
        }
    }
    out
}

/// Minimal TOML subset covering Codex `config.toml` `[mcp_servers.<name>]` tables.
fn parse_toml_lite(source: &str) -> Option<Value> {
    let text = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut root = Map::new();
    let mut current_path: Vec<String> = Vec::new();

    for raw_line in text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && !line.starts_with("[[") {
            let inner = line[1..line.len() - 1].trim();
            let parts = parse_toml_key_path(inner)?;
            ensure_toml_table(&mut root, &parts)?;
            current_path = parts;
            continue;
        }
        if let Some(eq) = find_toml_eq(line) {
            let key_part = line[..eq].trim();
            let val_part = line[eq + 1..].trim();
            let rel_parts = parse_toml_key_path(key_part)?;
            let mut full = current_path.clone();
            full.extend(rel_parts);
            let value = parse_toml_value(val_part)?;
            set_toml_path(&mut root, &full, value)?;
        }
    }
    Some(Value::Object(root))
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_dq = false;
    let mut in_sq = false;
    let mut esc = false;
    for (idx, ch) in line.char_indices() {
        if in_dq {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_dq = false;
            }
        } else if in_sq {
            if ch == '\'' {
                in_sq = false;
            }
        } else if ch == '"' {
            in_dq = true;
        } else if ch == '\'' {
            in_sq = true;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

fn find_toml_eq(line: &str) -> Option<usize> {
    let mut in_dq = false;
    let mut in_sq = false;
    let mut esc = false;
    for (idx, ch) in line.char_indices() {
        if in_dq {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_dq = false;
            }
        } else if in_sq {
            if ch == '\'' {
                in_sq = false;
            }
        } else if ch == '"' {
            in_dq = true;
        } else if ch == '\'' {
            in_sq = true;
        } else if ch == '=' {
            return Some(idx);
        }
    }
    None
}

fn parse_toml_key_path(raw: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let mut cur = raw.trim();
    while !cur.is_empty() {
        if cur.starts_with('"') {
            let end = skip_json_string(cur.as_bytes(), 0)?;
            let s: String = serde_json::from_str(&cur[..end]).ok()?;
            parts.push(s);
            cur = cur[end..].trim_start();
        } else if let Some(rest) = cur.strip_prefix('\'') {
            let end = rest.find('\'')?;
            parts.push(rest[..end].to_owned());
            cur = rest[end + 1..].trim_start();
        } else {
            let end = cur
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                .unwrap_or(cur.len());
            if end == 0 {
                return None;
            }
            parts.push(cur[..end].to_owned());
            cur = cur[end..].trim_start();
        }
        if let Some(rest) = cur.strip_prefix('.') {
            cur = rest.trim_start();
        } else if !cur.is_empty() {
            return None;
        }
    }
    (!parts.is_empty()).then_some(parts)
}

fn parse_toml_value(raw: &str) -> Option<Value> {
    let s = raw.trim();
    if s == "true" {
        return Some(Value::Bool(true));
    }
    if s == "false" {
        return Some(Value::Bool(false));
    }
    if s.starts_with('"') && s.ends_with('"') {
        return serde_json::from_str::<String>(s).ok().map(Value::String);
    }
    if s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2 {
        return Some(Value::String(s[1..s.len() - 1].to_owned()));
    }
    if s.starts_with('[') && s.ends_with(']') {
        let inner = s[1..s.len() - 1].trim();
        if inner.is_empty() {
            return Some(Value::Array(Vec::new()));
        }
        let mut items = Vec::new();
        for piece in split_toml_top_level(inner, ',') {
            let piece = piece.trim();
            if piece.is_empty() {
                continue;
            }
            items.push(parse_toml_value(piece)?);
        }
        return Some(Value::Array(items));
    }
    if s.starts_with('{') && s.ends_with('}') {
        let inner = s[1..s.len() - 1].trim();
        let mut map = Map::new();
        if !inner.is_empty() {
            for piece in split_toml_top_level(inner, ',') {
                let piece = piece.trim();
                if piece.is_empty() {
                    continue;
                }
                let eq = find_toml_eq(piece)?;
                let key = parse_toml_key_path(&piece[..eq])?;
                let val = parse_toml_value(&piece[eq + 1..])?;
                set_toml_path(&mut map, &key, val)?;
            }
        }
        return Some(Value::Object(map));
    }
    if let Ok(n) = s.replace('_', "").parse::<i64>() {
        return Some(json!(n));
    }
    if let Ok(n) = s.replace('_', "").parse::<f64>()
        && n.is_finite()
    {
        return Some(json!(n));
    }
    None
}

fn split_toml_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut in_dq = false;
    let mut in_sq = false;
    let mut esc = false;
    for (idx, ch) in s.char_indices() {
        if in_dq {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_dq = false;
            }
        } else if in_sq {
            if ch == '\'' {
                in_sq = false;
            }
        } else if ch == '"' {
            in_dq = true;
        } else if ch == '\'' {
            in_sq = true;
        } else if matches!(ch, '[' | '{') {
            depth += 1;
        } else if matches!(ch, ']' | '}') {
            depth = depth.saturating_sub(1);
        } else if ch == sep && depth == 0 {
            parts.push(&s[start..idx]);
            start = idx + ch.len_utf8();
        }
    }
    parts.push(&s[start..]);
    parts
}

fn ensure_toml_table(root: &mut Map<String, Value>, path: &[String]) -> Option<()> {
    let mut cur = root;
    for part in path {
        let entry = cur
            .entry(part.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        cur = entry.as_object_mut()?;
    }
    Some(())
}

fn set_toml_path(root: &mut Map<String, Value>, path: &[String], value: Value) -> Option<()> {
    let (last, parents) = path.split_last()?;
    let mut cur = root;
    for part in parents {
        let entry = cur
            .entry(part.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        cur = entry.as_object_mut()?;
    }
    cur.insert(last.clone(), value);
    Some(())
}

/// Minimal YAML reader for Hermes `config.yaml`'s `mcp_servers:` block.
fn parse_yaml_mcp_servers(text: &str) -> Option<Map<String, Value>> {
    let mut servers = Map::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let raw = lines[i];
        let trimmed = raw.trim();
        if trimmed == "mcp_servers:" || trimmed.starts_with("mcp_servers:") {
            let base_indent = raw.len() - raw.trim_start().len();
            i += 1;
            let mut cur_name: Option<String> = None;
            let mut cur_indent: Option<usize> = None;
            let mut cur_subkey: Option<String> = None;
            while i < lines.len() {
                let l = lines[i];
                let t = l.trim();
                if t.is_empty() || t.starts_with('#') {
                    i += 1;
                    continue;
                }
                let indent = l.len() - l.trim_start().len();
                if indent <= base_indent {
                    break;
                }
                let server_indent = *cur_indent.get_or_insert(indent);
                if indent == server_indent {
                    cur_subkey = None;
                    if let Some(colon) = t.find(':') {
                        let name = unquote_yaml(t[..colon].trim());
                        if !name.is_empty() {
                            servers.insert(name.clone(), Value::Object(Map::new()));
                            cur_name = Some(name);
                        }
                    }
                } else if let Some(ref name) = cur_name
                    && let Some(Value::Object(entry)) = servers.get_mut(name)
                {
                    if let Some(item) = t.strip_prefix("- ") {
                        if let Some(ref sub) = cur_subkey {
                            let arr = entry
                                .entry(sub.clone())
                                .or_insert_with(|| Value::Array(Vec::new()));
                            if let Some(vec) = arr.as_array_mut() {
                                vec.push(parse_yaml_scalar(item.trim()));
                            }
                        }
                    } else if let Some(colon) = t.find(':') {
                        let k = unquote_yaml(t[..colon].trim());
                        let v_raw = t[colon + 1..].trim();
                        if v_raw.is_empty() {
                            cur_subkey = Some(k);
                        } else if let Some(ref sub) = cur_subkey
                            && matches!(sub.as_str(), "env" | "headers")
                            && indent > server_indent + 2
                        {
                            let obj_entry = entry
                                .entry(sub.clone())
                                .or_insert_with(|| Value::Object(Map::new()));
                            if let Some(sub_map) = obj_entry.as_object_mut() {
                                sub_map.insert(k, parse_yaml_scalar(v_raw));
                            }
                        } else {
                            cur_subkey = None;
                            entry.insert(k, parse_yaml_scalar(v_raw));
                        }
                    }
                }
                i += 1;
            }
            return Some(servers);
        }
        i += 1;
    }
    None
}

fn unquote_yaml(s: &str) -> String {
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        s[1..s.len() - 1].to_owned()
    } else {
        s.to_owned()
    }
}

fn parse_yaml_scalar(raw: &str) -> Value {
    let s = raw.trim();
    if s.starts_with('[') && s.ends_with(']') {
        return parse_toml_value(s).unwrap_or_else(|| Value::String(s.to_owned()));
    }
    if s == "true" {
        return Value::Bool(true);
    }
    if s == "false" {
        return Value::Bool(false);
    }
    Value::String(unquote_yaml(s))
}

fn text_values(value: Option<&Value>) -> Option<Map<String, Value>> {
    let map = value?.as_object()?;
    let mut out = Map::new();
    for (k, v) in map {
        match v {
            Value::String(s) => {
                out.insert(k.clone(), Value::String(s.clone()));
            }
            Value::Number(n) => {
                out.insert(k.clone(), Value::String(n.to_string()));
            }
            Value::Bool(b) => {
                out.insert(k.clone(), Value::String(b.to_string()));
            }
            _ => {}
        }
    }
    Some(out)
}

fn paste_entry(source: &str, raw: &Map<String, Value>) -> Value {
    let headers_key = if source == "codex" {
        "http_headers"
    } else {
        "headers"
    };
    let headers = text_values(raw.get(headers_key));
    let make_remote = |kind: &str, url: &str| {
        let mut out = Map::new();
        out.insert("type".into(), json!(kind));
        out.insert("url".into(), json!(url));
        if let Some(h) = headers.clone() {
            out.insert("headers".into(), Value::Object(h));
        }
        Value::Object(out)
    };
    if source == "gemini" {
        if let Some(url) = raw.get("httpUrl").and_then(Value::as_str) {
            return make_remote("http", url);
        }
        if let Some(url) = raw.get("url").and_then(Value::as_str) {
            let kind = if raw.get("type").and_then(Value::as_str) == Some("http") {
                "http"
            } else {
                "sse"
            };
            return make_remote(kind, url);
        }
    } else if let Some(url) = raw.get("url").and_then(Value::as_str) {
        let kind = raw
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| raw.get("transport").and_then(Value::as_str))
            .unwrap_or("");
        let resolved = if kind.to_ascii_lowercase().contains("sse") {
            "sse"
        } else {
            "http"
        };
        return make_remote(resolved, url);
    }
    let mut out = Map::new();
    if let Some(cmd) = raw.get("command") {
        out.insert("command".into(), cmd.clone());
    }
    if let Some(args) = raw.get("args").and_then(Value::as_array) {
        let mapped: Vec<Value> = args
            .iter()
            .map(|a| match a {
                Value::Number(n) => Value::String(n.to_string()),
                other => other.clone(),
            })
            .collect();
        out.insert("args".into(), Value::Array(mapped));
    }
    if let Some(env) = text_values(raw.get("env")) {
        out.insert("env".into(), Value::Object(env));
    }
    Value::Object(out)
}

fn tool_entries(tool: &ToolSourceSpec) -> Option<Map<String, Value>> {
    let bytes = read_regular_limited(&tool.path, tool.max, true, false)?;
    let text = decode_utf8_no_nul(&bytes)?;
    match tool.format {
        ToolFormat::ClaudeJson => top_level_json_member(&text, "mcpServers")?
            .as_object()
            .cloned(),
        ToolFormat::Json => {
            let cleaned = without_trailing_commas(&without_json_comments(&text));
            let mut cur: Value = serde_json::from_str(&cleaned).ok()?;
            for part in tool.key.split('.') {
                cur = cur.as_object()?.get(part)?.clone();
            }
            cur.as_object().cloned()
        }
        ToolFormat::Toml => {
            let parsed = parse_toml_lite(&text)?;
            parsed.as_object()?.get(tool.key)?.as_object().cloned()
        }
        ToolFormat::Yaml => parse_yaml_mcp_servers(&text),
    }
}

fn find_tools(
    machine: &SetupMachine,
    current: &[(String, Js)],
    claude_user_mcp: bool,
) -> FoundTools {
    let mut taken_names = HashSet::new();
    let mut taken_ids = HashSet::new();
    for (name, raw) in current {
        taken_names.insert(name.clone());
        if let Ok(parsed) = registry::parse_stored(name, raw) {
            taken_ids.insert(server_identity(&parsed));
        }
    }
    let mut seen_names = HashSet::new();
    let mut seen_ids = HashSet::new();
    let mut fresh = Vec::new();
    let mut present = Vec::new();
    let mut conflicts = Vec::new();

    for tool in &setup_paths(machine).tools {
        if claude_user_mcp && tool.source == "claudeCode" {
            continue;
        }
        let Some(entries) = tool_entries(tool) else {
            continue;
        };
        for (raw_name, raw_val) in entries {
            let Some(raw_map) = raw_val.as_object() else {
                continue;
            };
            let slug = registry::slug_name(&raw_name);
            let wrapped = json!({ "mcpServers": { slug: paste_entry(tool.source, raw_map) } });
            let Ok(mut parsed) = registry::parse_import(&wrapped.to_string()) else {
                continue;
            };
            let Some((name, server)) = parsed.pop() else {
                continue;
            };
            let id = server_identity(&server);
            if seen_names.contains(&name) || seen_ids.contains(&id) {
                continue;
            }
            seen_names.insert(name.clone());
            seen_ids.insert(id.clone());
            let found = FoundTool {
                name,
                source: tool.source,
                server,
                identity: id,
            };
            if taken_ids.contains(&found.identity) {
                present.push(found);
            } else if taken_names.contains(&found.name) {
                conflicts.push(found);
            } else {
                fresh.push(found);
            }
        }
    }
    FoundTools {
        fresh,
        present,
        conflicts,
    }
}

// ---------------------------------------------------------------------------
// Grok Bot local cache & history (`server/grok-local.ts`, `grok-history.ts`)
// ---------------------------------------------------------------------------

fn grok_export_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^grok-bot-export[^/\\]*\.(?:json|md|txt)$")
            .expect("grok export filename regex")
    })
}

fn decode_base32_slice_id(file_name: &str) -> Option<String> {
    let stem = file_name.strip_suffix(".blob")?;
    let mut bytes = Vec::new();
    let mut bits = 0u32;
    let mut value = 0u32;
    for ch in stem.chars() {
        let up = ch.to_ascii_uppercase();
        let digit = match up {
            'A'..='Z' => (up as u32) - ('A' as u32),
            '2'..='7' => 26 + (up as u32) - ('2' as u32),
            _ => return None,
        };
        value = ((value << 5) | digit) & 0xfff;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push(((value >> bits) & 0xff) as u8);
        }
    }
    String::from_utf8(bytes).ok()
}

fn slice_kind(id: &str) -> Option<String> {
    let rest = id.strip_prefix(GROK_SLICE_PREFIX)?;
    let dot = rest.find('.')?;
    decode_percent_utf8(&rest[dot + 1..])
}

fn decode_percent_utf8(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn read_slice_value(path: &Path) -> Option<Map<String, Value>> {
    let raw = read_regular_limited(path, GROK_MAX_SLICE_BYTES, false, false)?;
    let text = String::from_utf8(raw).ok()?;
    let envelope: Value = serde_json::from_str(&text).ok()?;
    envelope.get("value")?.as_object().cloned()
}

struct GrokAppCache {
    folder: PathBuf,
    listing: Vec<String>,
    bots: Vec<Map<String, Value>>,
}

impl GrokAppCache {
    fn read_slice(&self, kind: &str) -> Option<Map<String, Value>> {
        let name = self.listing.iter().find(|n| {
            decode_base32_slice_id(n)
                .and_then(|id| slice_kind(&id))
                .as_deref()
                == Some(kind)
        })?;
        read_slice_value(&self.folder.join(name))
    }
}

fn open_grok_cache(machine: &SetupMachine) -> Option<GrokAppCache> {
    let candidates = [
        machine
            .home
            .join("Library")
            .join("Application Support")
            .join("Grok Bot")
            .join(GROK_CACHE_FOLDER),
        machine
            .home
            .join("AppData")
            .join("Roaming")
            .join("Grok Bot")
            .join(GROK_CACHE_FOLDER),
        machine
            .home
            .join(".config")
            .join("Grok Bot")
            .join(GROK_CACHE_FOLDER),
    ];
    let folder = candidates
        .into_iter()
        .find(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_dir()))?;
    let listing: Vec<String> = std::fs::read_dir(&folder)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let mut cache = GrokAppCache {
        folder,
        listing,
        bots: Vec::new(),
    };
    if let Some(roster) = cache.read_slice(GROK_ROSTER_SLICE)
        && let Some(rows) = roster.get("rows").and_then(Value::as_array)
    {
        cache.bots = rows
            .iter()
            .filter_map(Value::as_object)
            .filter(|row| row.get("isGroup").and_then(Value::as_bool) != Some(true))
            .cloned()
            .collect();
    }
    Some(cache)
}

fn shown_grok_name(val: Option<&Value>) -> String {
    let Some(s) = val.and_then(Value::as_str) else {
        return String::new();
    };
    let redacted = redact_secrets_in_text(trim(s));
    let mut out = String::new();
    let mut used = 0;
    for ch in redacted.chars() {
        let len = ch.len_utf16();
        if used + len > 200 {
            break;
        }
        out.push(ch);
        used += len;
    }
    out
}

fn look_for_grok_bot(machine: &SetupMachine) -> Value {
    let downloads = machine.home.join("Downloads");
    let mut entries: Vec<(String, f64, usize)> = std::fs::read_dir(&downloads)
        .ok()
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if !grok_export_file_re().is_match(&name) {
                        return None;
                    }
                    let meta = std::fs::symlink_metadata(downloads.join(&name)).ok()?;
                    if !meta.file_type().is_file() || meta.len() as usize > GROK_EXPORT_MAX_CHARS {
                        return None;
                    }
                    let mtime_ms = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
                    Some((name, mtime_ms, meta.len() as usize))
                })
                .collect()
        })
        .unwrap_or_default();
    entries.sort_by(|a, b| b.1.total_cmp(&a.1));
    entries.truncate(GROK_MAX_EXPORT_FILES);

    let mut budget = GROK_MAX_EXPORT_BYTES;
    let mut files = Vec::new();
    for (name, modified_at, size) in entries {
        if size > budget {
            continue;
        }
        if let Some(raw) =
            read_regular_limited(&downloads.join(&name), GROK_EXPORT_MAX_CHARS, false, false)
        {
            budget = budget.saturating_sub(raw.len());
            let text = String::from_utf8_lossy(&raw).into_owned();
            files.push(json!({
                "name": name,
                "modifiedAt": modified_at,
                "text": text,
            }));
        }
    }

    let bots: Vec<String> = open_grok_cache(machine)
        .map(|c| {
            c.bots
                .iter()
                .map(|r| shown_grok_name(r.get("name")))
                .filter(|n| !n.is_empty())
                .collect()
        })
        .unwrap_or_default();

    json!({ "files": files, "bots": bots })
}

enum GrokChat {
    Entries(Vec<Value>),
    Reason(&'static str),
}

fn read_grok_chat(machine: &SetupMachine, export_name: &str) -> GrokChat {
    let Some(cache) = open_grok_cache(machine) else {
        return GrokChat::Reason("noApp");
    };
    static HEX8: OnceLock<Regex> = OnceLock::new();
    let hex8 = HEX8.get_or_init(|| Regex::new(r"\b[0-9a-f]{8}\b").expect("hex8 regex"));
    let name = trim(export_name).to_lowercase();
    let tokens: Vec<&str> = hex8.find_iter(&name).map(|m| m.as_str()).collect();
    let tagged = |row: &Map<String, Value>| -> bool {
        let id_low = row
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        tokens.iter().any(|tok| id_low.starts_with(tok))
    };
    let named: Vec<&Map<String, Value>> = cache
        .bots
        .iter()
        .filter(|row| {
            let has_id = row
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            let Some(rname) = row.get("name").and_then(Value::as_str) else {
                return false;
            };
            let rk = trim(rname).to_lowercase();
            has_id && (rk == name || (tagged(row) && name.contains(&rk)))
        })
        .collect();
    let picked: Vec<&Map<String, Value>> = if named.len() > 1 {
        named.iter().copied().filter(|r| tagged(r)).collect()
    } else {
        named.clone()
    };
    let row = if picked.len() == 1 {
        picked[0]
    } else if !named.is_empty() {
        return GrokChat::Reason("ambiguous");
    } else {
        return GrokChat::Reason("noMatch");
    };
    let Some(row_id) = row.get("id").and_then(Value::as_str) else {
        return GrokChat::Reason("noMatch");
    };
    let entries = cache
        .read_slice(&format!("{GROK_CHAT_SLICE}{row_id}"))
        .and_then(|s| s.get("entries").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    if entries.is_empty() {
        GrokChat::Reason("empty")
    } else {
        GrokChat::Entries(entries)
    }
}

fn grok_words(v: Option<&Value>) -> &str {
    v.and_then(Value::as_str).map(trim).unwrap_or("")
}

fn grok_join_lines(parts: &[String]) -> String {
    parts
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

fn grok_widget_text(message: &Map<String, Value>, entry: &Map<String, Value>) -> String {
    let widget = message.get("widget").and_then(Value::as_object);
    let prompt = widget.map(|w| grok_words(w.get("prompt"))).unwrap_or("");
    let options: Vec<&Map<String, Value>> = widget
        .and_then(|w| w.get("options"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let responded = entry.get("respondedValue");
    let picked = options
        .iter()
        .find(|opt| opt.get("value") == responded && responded.is_some())
        .and_then(|opt| opt.get("label"))
        .or(responded);
    let choices_line = if options.is_empty() {
        String::new()
    } else {
        let labels: Vec<&str> = options
            .iter()
            .map(|o| grok_words(o.get("label")))
            .filter(|s| !s.is_empty())
            .collect();
        format!("Choices: {}", labels.join(", "))
    };
    let picked_words = grok_words(picked);
    let answer_line = if !picked_words.is_empty() {
        format!("Answer: {picked_words}")
    } else if entry.get("widgetSkipped") == Some(&Value::Bool(true)) {
        "Skipped".to_owned()
    } else {
        String::new()
    };
    grok_join_lines(&[prompt.to_owned(), choices_line, answer_line])
}

fn grok_entry_line(entry: &Map<String, Value>) -> Option<(&'static str, String)> {
    match grok_words(entry.get("kind")) {
        "message" => {
            let role = match entry.get("role").and_then(Value::as_str)? {
                "user" => "user",
                "assistant" => "bot",
                _ => return None,
            };
            let from = entry
                .get("fromAgent")
                .and_then(Value::as_object)
                .map(|m| grok_words(m.get("name")))
                .unwrap_or("");
            let to = entry
                .get("toAgent")
                .and_then(Value::as_object)
                .map(|m| grok_words(m.get("name")))
                .unwrap_or("");
            let content = grok_words(entry.get("content"));
            let text = if content.is_empty() {
                String::new()
            } else if !from.is_empty() {
                format!("{from}:\n{content}")
            } else if !to.is_empty() {
                format!("To {to}:\n{content}")
            } else {
                content.to_owned()
            };
            Some((role, text))
        }
        "send-message" => {
            let msg = entry.get("message").and_then(Value::as_object)?;
            let text = match grok_words(msg.get("type")) {
                "text" => {
                    let images = msg
                        .get("images")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    let img_line = match images {
                        0 => String::new(),
                        1 => "Sent 1 image".to_owned(),
                        n => format!("Sent {n} images"),
                    };
                    grok_join_lines(&[grok_words(msg.get("content")).to_owned(), img_line])
                }
                "widget" => grok_widget_text(msg, entry),
                "bot-template-share" => {
                    let name = grok_words(msg.get("name"));
                    if name.is_empty() {
                        String::new()
                    } else {
                        let url = grok_words(msg.get("shareUrl"));
                        if url.is_empty() {
                            format!("Shared the Bot template \"{name}\"")
                        } else {
                            format!("Shared the Bot template \"{name}\": {url}")
                        }
                    }
                }
                "connector" => {
                    let conn = grok_words(msg.get("connector"));
                    if conn.is_empty() {
                        String::new()
                    } else {
                        format!("Asked to connect {conn}")
                    }
                }
                _ => return None,
            };
            Some(("bot", text))
        }
        "event" => {
            let ev = entry.get("event").and_then(Value::as_object)?;
            if ev.get("type").and_then(Value::as_str) != Some("automation-changed") {
                return None;
            }
            let name = grok_words(ev.get("automationName"));
            if name.is_empty() {
                return None;
            }
            let action = grok_words(ev.get("action"));
            let line = format!("Routine \"{name}\" {action}");
            Some(("bot", line.trim().to_owned()))
        }
        _ => None,
    }
}

fn grok_chat_messages(entries: &[Value]) -> Vec<Obj> {
    let mut ordered: Vec<(i64, i64, &Map<String, Value>)> = entries
        .iter()
        .filter_map(|v| {
            let map = v.as_object()?;
            let seq_f = map.get("seq")?.as_f64()?;
            if !seq_f.is_finite() || seq_f.fract() != 0.0 || seq_f.abs() > 9_007_199_254_740_991.0 {
                return None;
            }
            let ts_f = map.get("timestampMs")?.as_f64()?;
            if !ts_f.is_finite() {
                return None;
            }
            Some((seq_f as i64, ts_f as i64, map))
        })
        .collect();
    ordered.sort_by_key(|(seq, _, _)| *seq);

    let mut messages: Vec<Obj> = Vec::new();
    let mut prev_seq: Option<i64> = None;
    for (seq, ts, entry) in ordered {
        if prev_seq == Some(seq) {
            continue;
        }
        prev_seq = Some(seq);
        let Some((role, raw_text)) = grok_entry_line(entry) else {
            continue;
        };
        if raw_text.is_empty() {
            continue;
        }
        let text = redact_secrets_in_text(&raw_text);
        if text.is_empty() {
            continue;
        }
        let parent_id = messages
            .last()
            .and_then(|m| get_str(m, "id"))
            .map(str::to_owned);
        let mut msg = Obj::new();
        msg.insert("id".into(), json!(format!("grok-{seq}")));
        msg.insert("kind".into(), json!("text"));
        msg.insert("role".into(), json!(role));
        msg.insert("text".into(), json!(text));
        msg.insert("at".into(), json!(ts));
        msg.insert(
            "parentId".into(),
            parent_id.map_or(Value::Null, Value::String),
        );
        messages.push(msg);
    }
    messages
}

#[cfg(test)]
mod tests {
    use crate::config::Settings;
    use crate::visibility::Viewer;

    use super::*;

    fn test_app(env: HashMap<String, String>, config_json: &str) -> (Arc<App>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("orb-setup-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), config_json).unwrap();
        let app = App::open(Settings::load(&dir, &env).unwrap()).unwrap();
        (app, dir)
    }

    async fn call_req(
        app: &Arc<App>,
        method: &str,
        path: &str,
        body: &str,
        content_type: Option<&str>,
        is_paired: bool,
        is_service: bool,
    ) -> (u16, Vec<(String, String)>, Value) {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let incoming = Incoming {
            method,
            path,
            query,
            last_event_id: None,
            viewer: Viewer::All,
            is_admin: !is_service,
            is_paired_session: is_paired,
            companion: false,
            actor_key: None,
            sender: None,
            session_id: None,
            session_live: None,
            authorization: None,
            content_type: content_type.map(str::to_owned),
            content_length: None,
            range: None,
            computer_secret: None,
            if_none_match: None,
            companion_device: None,
            has_origin: false,
            is_same_origin: true,
            is_service,
            companion_device_header: None,
            body: body.as_bytes(),
            body_too_large: false,
        };
        match app.handle(incoming).await {
            Answer::Json(s, raw) => (s, vec![], serde_json::from_str(&raw).unwrap()),
            Answer::Bytes {
                status,
                headers,
                body,
            } => (
                status,
                headers,
                serde_json::from_slice(&body).unwrap_or(Value::Null),
            ),
            Answer::Empty(s, _) => (s, vec![], Value::Null),
            Answer::NotPorted(reason) => (501, vec![], json!({ "notPorted": reason })),
            Answer::Events(_) => (200, vec![], json!("events")),
            Answer::Pass => (0, vec![], Value::Null),
        }
    }

    fn encode_grok_slice(kind: &str) -> String {
        let id = format!("{GROK_SLICE_PREFIX}acct%2E1.{kind}");
        const ALPHA: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
        let mut out = String::new();
        let mut bits = 0u32;
        let mut val = 0u32;
        for &b in id.as_bytes() {
            val = (val << 8) | u32::from(b);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                out.push(ALPHA[((val >> bits) & 31) as usize] as char);
            }
        }
        if bits > 0 {
            out.push(ALPHA[((val << (5 - bits)) & 31) as usize] as char);
        }
        format!("{out}.blob")
    }

    #[test]
    fn grok_slice_base32_and_kind_decoding() {
        let fname = encode_grok_slice(GROK_ROSTER_SLICE);
        let decoded = decode_base32_slice_id(&fname).unwrap();
        assert_eq!(slice_kind(&decoded).as_deref(), Some(GROK_ROSTER_SLICE));
    }

    #[test]
    fn json_comment_and_trailing_comma_stripping() {
        let raw = r#"{
            // comment
            "mcpServers": {
                "a": { "url": "https://example.com//not-a-comment", /* block */ },
            },
        }"#;
        let cleaned = without_trailing_commas(&without_json_comments(raw));
        let parsed: Value = serde_json::from_str(&cleaned).unwrap();
        assert_eq!(
            parsed["mcpServers"]["a"]["url"],
            "https://example.com//not-a-comment"
        );
    }

    #[test]
    fn toml_lite_reads_codex_mcp_servers() {
        let raw = r#"
[mcp_servers.notion]
url = "https://mcp.notion.com/mcp"
http_headers = { Authorization = "Bearer tok" }
"#;
        let parsed = parse_toml_lite(raw).unwrap();
        assert_eq!(
            parsed["mcp_servers"]["notion"]["url"],
            "https://mcp.notion.com/mcp"
        );
        assert_eq!(
            parsed["mcp_servers"]["notion"]["http_headers"]["Authorization"],
            "Bearer tok"
        );
    }

    #[tokio::test]
    async fn f01_setup_request_lifecycle_validation_and_rollback() {
        let (app, dir) = test_app(
            HashMap::new(),
            r#"{"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
        );
        // Create a blank bot (gets setupOffer: true on its initial greeting).
        let (s, _, created) = call_req(
            &app,
            "POST",
            "/api/bots",
            r#"{"name":"Ava"}"#,
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 201);
        let bot_id = created["bot"]["id"].as_str().unwrap().to_owned();
        let thread_id = created["bot"]["threadId"].as_str().unwrap().to_owned();

        // Missing or bad threadId -> 400.
        let (s, _, b) = call_req(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/setup-request"),
            "{}",
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 400);
        assert_eq!(b["error"], "threadId is required");

        // Bad text -> 400.
        let (s, _, _) = call_req(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/setup-request"),
            &json!({ "threadId": thread_id, "text": "   " }).to_string(),
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 400);

        // Press "Something else" (no text) -> 200 with bot line and task.setupRequest set.
        let (s, _, b) = call_req(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/setup-request"),
            &json!({ "threadId": thread_id }).to_string(),
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 200);
        assert_eq!(b["ok"], true);
        assert!(b["message"]["text"].as_str().unwrap().starts_with("Great."));

        // Second press -> idempotent already: true.
        let (s, _, b) = call_req(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/setup-request"),
            &json!({ "threadId": thread_id }).to_string(),
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 200);
        assert_eq!(b, json!({ "ok": true, "already": true }));

        // DELETE clears setupRequest and closes setupOffer.
        let (s, _, b) = call_req(
            &app,
            "DELETE",
            &format!("/api/bots/{bot_id}/setup-request"),
            &json!({ "threadId": thread_id }).to_string(),
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 200);
        assert_eq!(b, json!({ "ok": true }));

        // Subsequent POST fails with 409 because setupOffer was closed.
        let (s, _, b) = call_req(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/setup-request"),
            &json!({ "threadId": thread_id }).to_string(),
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 409);
        assert_eq!(b["errorKey"], "serverError.setup.started");

        // Unknown thread -> 404.
        let (s, _, b) = call_req(
            &app,
            "DELETE",
            &format!("/api/bots/{bot_id}/setup-request"),
            r#"{"threadId":"missing-thread"}"#,
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 404);
        assert_eq!(b["errorKey"], "serverError.setup.missingConversation");

        // Picked text on a real (non-fixture) bot hits 501 and rolls back task.setupRequest cleanly.
        let (s, _, created2) = call_req(
            &app,
            "POST",
            "/api/bots",
            r#"{"name":"Bea"}"#,
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 201);
        let bot2 = created2["bot"]["id"].as_str().unwrap().to_owned();
        let thread2 = created2["bot"]["threadId"].as_str().unwrap().to_owned();
        let (s, _, _) = call_req(
            &app,
            "POST",
            &format!("/api/bots/{bot2}/setup-request"),
            &json!({ "threadId": thread2, "text": "Research and digging into topics" }).to_string(),
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 501);
        assert!(
            app.store()
                .task_by_thread(&bot2, &thread2)
                .and_then(|t| get(t, "setupRequest"))
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn f02_setup_import_gates_local_import_and_grok_history() {
        // Non-desktop server refuses all 4 paths with 403 LOCAL_ONLY and wrong methods with 405.
        let (non_local, dir_nl) = test_app(HashMap::new(), "{}");
        for (m, p) in [
            ("GET", "/api/setup-import"),
            ("POST", "/api/setup-import"),
            ("GET", "/api/setup-import/grok"),
            ("GET", "/api/setup-import/grok/connector"),
            ("POST", "/api/setup-import/grok/connector"),
            ("DELETE", "/api/setup-import/grok/connector"),
            ("POST", "/api/setup-import/grok/history"),
        ] {
            let (s, _, b) = call_req(&non_local, m, p, "{}", None, false, false).await;
            assert_eq!(s, 403, "{m} {p}");
            assert_eq!(b["error"], LOCAL_ONLY);
        }
        let (s, _, _) = call_req(
            &non_local,
            "DELETE",
            "/api/setup-import",
            "",
            None,
            false,
            false,
        )
        .await;
        assert_eq!(s, 405);
        let _ = std::fs::remove_dir_all(&dir_nl);

        // Desktop-local fixture home with skill, MCP server, Downloads export, and Grok Bot cache.
        let fake_home = std::env::temp_dir().join(format!("orb-f02-home-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(fake_home.join(".claude/skills/pdf")).unwrap();
        std::fs::write(
            fake_home.join(".claude/skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: Works with PDF files.\n---\n\nRead the PDF.\n",
        )
        .unwrap();
        std::fs::create_dir_all(fake_home.join(".cursor")).unwrap();
        std::fs::write(
            fake_home.join(".cursor/mcp.json"),
            r#"{"mcpServers":{"notion":{"url":"https://mcp.notion.com/mcp","headers":{"Authorization":"Bearer notion_secret"}}}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(fake_home.join("Downloads")).unwrap();
        std::fs::write(
            fake_home.join("Downloads/grok-bot-export-drew.json"),
            "export-reply",
        )
        .unwrap();
        let grok_cache =
            fake_home.join("Library/Application Support/Grok Bot/sand-client-persistence");
        std::fs::create_dir_all(&grok_cache).unwrap();
        let grok_id = "d0bdfa13-0000-4000-8000-000000000003";
        std::fs::write(
            grok_cache.join(encode_grok_slice(GROK_ROSTER_SLICE)),
            json!({ "schemaVersion": 1, "value": { "rows": [{ "id": grok_id, "name": "Drew" }] } })
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            grok_cache.join(encode_grok_slice(&format!("{GROK_CHAT_SLICE}{grok_id}"))),
            json!({
                "schemaVersion": 1,
                "value": {
                    "entries": [
                        { "kind": "message", "seq": 1, "role": "user", "content": "Draft the launch email", "timestampMs": 1_790_000_000_000i64 },
                        { "kind": "send-message", "seq": 3, "message": { "type": "text", "content": "Here's a draft." }, "timestampMs": 1_790_000_060_000i64 },
                        { "kind": "send-message", "seq": 4, "message": { "type": "widget", "widget": { "prompt": "Send it?", "options": [{ "label": "Yes", "value": "y" }] } }, "respondedValue": "y", "timestampMs": 1_790_000_120_000i64 }
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();

        let env_local = HashMap::from([
            ("OMB_DESKTOP_PARENT".to_owned(), "1".to_owned()),
            ("HOME".to_owned(), fake_home.to_string_lossy().into_owned()),
            (
                "OMB_CLOUDFLARED_PATH".to_owned(),
                "/no/such/cloudflared".to_owned(),
            ),
        ]);
        let (app, dir) = test_app(env_local, "{}");

        // Paired & service callers still refused 403 even on desktop!
        let (s, _, _) = call_req(&app, "GET", "/api/setup-import", "", None, true, false).await;
        assert_eq!(s, 403);
        let (s, _, _) = call_req(&app, "GET", "/api/setup-import", "", None, false, true).await;
        assert_eq!(s, 403);

        // GET /api/setup-import finds pdf skill and notion MCP server.
        let (s, headers, b) =
            call_req(&app, "GET", "/api/setup-import", "", None, false, false).await;
        assert_eq!(s, 200);
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "no-store")
        );
        assert_eq!(
            b,
            json!({
                "skills": [{ "name": "pdf", "source": "claudeCode" }],
                "tools": [{ "name": "notion", "source": "cursor" }],
            })
        );

        // POST /api/setup-import brings both in without leaking notion_secret in response.
        let (s, _, b) = call_req(
            &app,
            "POST",
            "/api/setup-import",
            r#"{"skills":true,"tools":true}"#,
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 200);
        assert!(!b.to_string().contains("notion_secret"));
        assert_eq!(
            b,
            json!({
                "skills": { "added": ["pdf"], "present": [], "skipped": [], "filesLeftOut": 0, "review": [] },
                "tools": { "added": ["notion"], "present": [], "skipped": [] },
            })
        );

        // Re-detect returns empty since both are already imported.
        let (s, _, b) = call_req(&app, "GET", "/api/setup-import", "", None, false, false).await;
        assert_eq!(s, 200);
        assert_eq!(b, json!({ "skills": [], "tools": [] }));

        // GET /api/setup-import/grok finds export file and roster bot.
        let (s, _, b) = call_req(
            &app,
            "GET",
            "/api/setup-import/grok",
            "",
            None,
            false,
            false,
        )
        .await;
        assert_eq!(s, 200);
        assert_eq!(b["bots"], json!(["Drew"]));
        assert_eq!(b["files"][0]["name"], "grok-bot-export-drew.json");
        assert_eq!(b["files"][0]["text"], "export-reply");

        // Grok connector when cloudflared missing -> 200 available: false; bad after -> 400.
        let (s, _, b) = call_req(
            &app,
            "POST",
            "/api/setup-import/grok/connector",
            "{}",
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 200);
        assert_eq!(b, json!({ "available": false, "arrived": [] }));

        let (s, _, _) = call_req(
            &app,
            "GET",
            "/api/setup-import/grok/connector?after=-1",
            "",
            None,
            false,
            false,
        )
        .await;
        assert_eq!(s, 400);

        // POST /api/setup-import/grok/history imports 3 messages idempotently.
        let bot_id = get_str(&app.store().bots[0], "id").unwrap().to_owned();
        let (s, _, b) = call_req(
            &app,
            "POST",
            "/api/setup-import/grok/history",
            &json!({ "botId": bot_id, "grokName": "Drew" }).to_string(),
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 200);
        assert_eq!(b, json!({ "messages": 3 }));

        // Second call is idempotent.
        let (s, _, b) = call_req(
            &app,
            "POST",
            "/api/setup-import/grok/history",
            &json!({ "botId": bot_id, "grokName": "Drew" }).to_string(),
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 200);
        assert_eq!(b, json!({ "messages": 3 }));

        // Unknown bot -> 404.
        let (s, _, _) = call_req(
            &app,
            "POST",
            "/api/setup-import/grok/history",
            r#"{"botId":"no-such-bot","grokName":"Drew"}"#,
            Some("application/json"),
            false,
            false,
        )
        .await;
        assert_eq!(s, 404);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&fake_home);
    }
}
