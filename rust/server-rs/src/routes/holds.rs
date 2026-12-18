//! Pause holds and emergency turn stop (feature F46):
//! - `POST /api/groups/{id}/holds` (`server/routes/room-holds.ts`)
//! - `GET /api/paused` (`server/routes/bot-holds.ts`, `server/host/bot-holds.ts`)
//! - `POST /api/paused` (`server/routes/bot-holds.ts`, `server/host/bot-holds.ts`)
//! - `POST /api/turns/stop` (`server/routes/bot-holds.ts`)

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::js::{Obj, get_str, trim, utf16_len};
use crate::store::write_atomic_mode;
use crate::turn::App;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, is_id, json_answer, read_body, read_body_limited};

pub(crate) const BOT_HELD_CODE: &str = "bot_held";

const PAUSED_FILE: &str = "paused-bots.json";
const PAUSE_BODY_LIMIT: usize = 4_096;
const STOP_BODY_LIMIT: usize = 64_000;
const MAX_STOP_BOTS: usize = 1_000;
const MAX_ID_LEN: usize = 200;

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "POST /api/groups/{id}/holds",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("groups"), Seg::Id, Seg::Lit("holds")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.post_group_holds(&req, p[0])),
    },
    RouteSpec {
        label: "GET /api/paused",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("paused")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, _| app.get_paused()),
    },
    RouteSpec {
        label: "POST /api/paused",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("paused")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_paused(&req)),
    },
    RouteSpec {
        label: "POST /api/turns/stop",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("turns"), Seg::Lit("stop")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_turns_stop(&req)),
    },
];

#[derive(Debug, Clone, Default)]
pub(crate) struct PausedState {
    pub bots: Vec<String>,
    pub departments: Vec<String>,
    pub all: bool,
}

fn section_key(section: Option<&str>) -> &str {
    section.map(trim).unwrap_or("")
}

fn dedupe_valid_strings(value: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        let Some(s) = item.as_str() else {
            continue;
        };
        let len = utf16_len(s);
        if len > 0 && len <= MAX_ID_LEN && seen.insert(s.to_owned()) {
            out.push(s.to_owned());
        }
    }
    out
}

pub(crate) fn load_paused_state(data_dir: &Path) -> PausedState {
    let path = data_dir.join(PAUSED_FILE);
    let Ok(text) = fs::read_to_string(&path) else {
        return PausedState::default();
    };
    let Ok(Value::Object(raw)) = serde_json::from_str::<Value>(&text) else {
        return PausedState::default();
    };
    PausedState {
        bots: dedupe_valid_strings(raw.get("bots")),
        departments: dedupe_valid_strings(raw.get("departments")),
        all: raw.get("all") == Some(&Value::Bool(true)),
    }
}

fn save_paused_state(data_dir: &Path, state: &PausedState) -> Result<(), String> {
    let mut obj = Map::new();
    obj.insert("v".into(), json!(1));
    obj.insert("bots".into(), json!(state.bots));
    obj.insert("departments".into(), json!(state.departments));
    if state.all {
        obj.insert("all".into(), Value::Bool(true));
    }
    let mut text = serde_json::to_string_pretty(&Value::Object(obj))
        .map_err(|err| format!("serialize paused-bots.json: {err}"))?;
    text.push('\n');
    write_atomic_mode(&data_dir.join(PAUSED_FILE), &text, 0o600)
}

impl PausedState {
    pub(super) fn state_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("bots".into(), json!(self.bots));
        obj.insert("departments".into(), json!(self.departments));
        if self.all {
            obj.insert("all".into(), Value::Bool(true));
        }
        Value::Object(obj)
    }

    pub(crate) fn is_held(&self, bot: &Obj) -> bool {
        if self.all {
            return true;
        }
        if let Some(id) = get_str(bot, "id")
            && self.bots.iter().any(|b| b == id)
        {
            return true;
        }
        let key = section_key(get_str(bot, "section"));
        !key.is_empty() && self.departments.iter().any(|d| d == key)
    }

    /// `botHolds.text(botId)` (`server/host/bot-holds.ts:74-80`): exact English refusal sentence
    /// for a paused bot (`all` -> `bot` -> `department`), or `None` when not paused.
    pub(crate) fn refusal_text(&self, bot: &Obj) -> Option<String> {
        if !self.is_held(bot) {
            return None;
        }
        let name = get_str(bot, "name").unwrap_or("");
        if self.all {
            return Some(format!(
                "Every bot is paused, so {name} takes no new work. Resume every bot from any bot\u{2019}s menu in the sidebar."
            ));
        }
        if let Some(id) = get_str(bot, "id")
            && self.bots.iter().any(|b| b == id)
        {
            return Some(format!(
                "{name} is paused, so it takes no new work. Resume it from its menu in the sidebar."
            ));
        }
        let key = section_key(get_str(bot, "section"));
        if !key.is_empty() && self.departments.iter().any(|d| d == key) {
            return Some(format!(
                "{name} is paused with the {key} department, so it takes no new work. Resume the department from its menu in the sidebar."
            ));
        }
        None
    }

    pub(super) fn held_bots(&self, bots: &[Obj]) -> Vec<String> {
        bots.iter()
            .filter(|b| self.is_held(b))
            .filter_map(|b| get_str(b, "id").map(str::to_owned))
            .collect()
    }
}

fn err_json(status: u16, msg: &str) -> Answer {
    json_answer(status, json!({ "error": msg }))
}

enum PauseRequest {
    Bot { id: String, paused: bool },
    Department { id: String, paused: bool },
    All { paused: bool },
}

fn parse_pause_body(body: &Value) -> Option<PauseRequest> {
    let Value::Object(map) = body else {
        return None;
    };
    let kind = map.get("kind").and_then(Value::as_str)?;
    let paused = map.get("paused").and_then(Value::as_bool)?;
    match kind {
        "all" => {
            if map.len() != 2 {
                return None;
            }
            Some(PauseRequest::All { paused })
        }
        "bot" | "department" => {
            if map.len() != 3 {
                return None;
            }
            let raw_id = map.get("id").and_then(Value::as_str)?;
            let id = trim(raw_id).to_owned();
            let len = utf16_len(&id);
            if len == 0 || len > MAX_ID_LEN {
                return None;
            }
            if kind == "bot" {
                Some(PauseRequest::Bot { id, paused })
            } else {
                Some(PauseRequest::Department { id, paused })
            }
        }
        _ => None,
    }
}

enum StopRequest {
    All,
    Bots(Vec<String>),
}

fn parse_stop_body(body: &Value) -> Option<StopRequest> {
    let Value::Object(map) = body else {
        return None;
    };
    if map.len() != 1 {
        return None;
    }
    if map.get("all") == Some(&Value::Bool(true)) {
        return Some(StopRequest::All);
    }
    let Value::Array(items) = map.get("botIds")? else {
        return None;
    };
    if items.is_empty() || items.len() > MAX_STOP_BOTS {
        return None;
    }
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let raw = item.as_str()?;
        let trimmed = trim(raw).to_owned();
        let len = utf16_len(&trimmed);
        if len == 0 || len > MAX_ID_LEN {
            return None;
        }
        ids.push(trimmed);
    }
    Some(StopRequest::Bots(ids))
}

impl App {
    pub(super) fn fill_paused_into_config(&self, status: &mut Value) {
        let Value::Object(map) = status else {
            return;
        };
        let state = load_paused_state(self.data_dir());
        let held = {
            let store = self.store();
            state.held_bots(&store.bots)
        };
        map.insert("pausedByPerson".into(), state.state_json());
        map.insert("heldBots".into(), json!(held));
    }

    /// `botHolds.forget("bot", botId)` (`server/host/bot-holds.ts:101-107`): removes a deleted bot
    /// from `paused-bots.json` if present; no-op (no disk write) when not paused.
    pub(super) fn forget_paused_bot(&self, store: &crate::store::Store, bot_id: &str) {
        let mut state = load_paused_state(self.data_dir());
        let before = state.bots.len();
        state.bots.retain(|item| item != bot_id);
        if state.bots.len() != before && save_paused_state(self.data_dir(), &state).is_ok() {
            self.broadcast_config_changed(store);
        }
    }

    /// `botHolds.forget("department", name)` (`server/host/bot-holds.ts:101-107`): no-op if absent.
    pub(super) fn forget_paused_department(&self, store: &crate::store::Store, name: &str) {
        let key = section_key(Some(name));
        let mut state = load_paused_state(self.data_dir());
        let before = state.departments.len();
        state.departments.retain(|item| item != key);
        if state.departments.len() != before && save_paused_state(self.data_dir(), &state).is_ok() {
            self.broadcast_config_changed(store);
        }
    }

    /// `botHolds.rename(from, to)` (`server/host/bot-holds.ts:108-113`): keeps a paused department
    /// paused under its new name; no-op if absent.
    pub(super) fn rename_paused_department(
        &self,
        store: &crate::store::Store,
        from: &str,
        to: &str,
    ) {
        let from_key = section_key(Some(from));
        let to_key = section_key(Some(to)).to_owned();
        let mut state = load_paused_state(self.data_dir());
        if !state.departments.iter().any(|item| item == from_key) {
            return;
        }
        let mut next = Vec::with_capacity(state.departments.len());
        let mut seen = HashSet::new();
        for item in state.departments {
            let mapped = if item == from_key {
                to_key.clone()
            } else {
                item
            };
            if seen.insert(mapped.clone()) {
                next.push(mapped);
            }
        }
        state.departments = next;
        if save_paused_state(self.data_dir(), &state).is_ok() {
            self.broadcast_config_changed(store);
        }
    }

    fn stop_bots_work(&self, bot_ids: &[String]) -> usize {
        self.stop_bots_direct_threads(bot_ids)
    }

    pub(super) fn post_group_holds(&self, req: &Incoming<'_>, _group_id: &str) -> Answer {
        let body = match read_body(req.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let valid = match body {
            Value::Object(ref map) if map.len() == 2 => {
                let bot_ok = map.get("botId").and_then(Value::as_str).is_some_and(is_id);
                let held_ok = map.get("held").and_then(Value::as_bool).is_some();
                bot_ok && held_ok
            }
            _ => false,
        };
        if !valid {
            return err_json(
                400,
                "body must be {\"botId\": \"<room member id>\", \"held\": true}",
            );
        }
        // Owned personal places always have groups == [].
        err_json(404, "no such room")
    }

    pub(super) fn get_paused(&self) -> Answer {
        let state = load_paused_state(self.data_dir());
        let held = {
            let store = self.store();
            state.held_bots(&store.bots)
        };
        let mut out = Map::new();
        out.insert("bots".into(), json!(state.bots));
        out.insert("departments".into(), json!(state.departments));
        if state.all {
            out.insert("all".into(), Value::Bool(true));
        }
        out.insert("heldBots".into(), json!(held));
        json_answer(200, Value::Object(out))
    }

    pub(super) fn post_paused(&self, req: &Incoming<'_>) -> Answer {
        let body = read_body_limited(req.body_slice(), PAUSE_BODY_LIMIT).unwrap_or(Value::Null);
        let Some(parsed) = parse_pause_body(&body) else {
            return err_json(
                400,
                "Send kind (bot or department) with id, or kind all, and paused (true or false).",
            );
        };
        let (paused, newly_held, state, held_after) = {
            let store = self.store();
            match &parsed {
                PauseRequest::Bot { id, .. } => {
                    if store.bot(id).is_none() {
                        return err_json(404, "No such bot.");
                    }
                }
                PauseRequest::Department { id, .. } => {
                    let sections = store.sections();
                    if !sections.iter().any(|s| s == id) {
                        return err_json(404, "No such department.");
                    }
                }
                PauseRequest::All { .. } => {}
            }
            let mut state = load_paused_state(self.data_dir());
            let before: HashSet<String> = state.held_bots(&store.bots).into_iter().collect();
            let paused = match parsed {
                PauseRequest::All { paused } => {
                    state.all = paused;
                    paused
                }
                PauseRequest::Bot { id, paused } => {
                    if paused {
                        if !state.bots.contains(&id) {
                            state.bots.push(id);
                        }
                    } else {
                        state.bots.retain(|item| item != &id);
                    }
                    paused
                }
                PauseRequest::Department { id, paused } => {
                    let key = section_key(Some(&id)).to_owned();
                    if paused {
                        if !state.departments.contains(&key) {
                            state.departments.push(key);
                        }
                    } else {
                        state.departments.retain(|item| item != &key);
                    }
                    paused
                }
            };
            if let Err(err) = save_paused_state(self.data_dir(), &state) {
                return err_json(500, &err);
            }
            self.broadcast_config_changed(&store);
            let held_after = state.held_bots(&store.bots);
            let newly_held: Vec<String> = held_after
                .iter()
                .filter(|id| !before.contains(*id))
                .cloned()
                .collect();
            (paused, newly_held, state, held_after)
        };
        let stopped = if paused && !newly_held.is_empty() {
            self.stop_bots_work(&newly_held)
        } else {
            0
        };
        let mut out = Map::new();
        out.insert("bots".into(), json!(state.bots));
        out.insert("departments".into(), json!(state.departments));
        if state.all {
            out.insert("all".into(), Value::Bool(true));
        }
        out.insert("heldBots".into(), json!(held_after));
        out.insert("stopped".into(), json!(stopped));
        json_answer(200, Value::Object(out))
    }

    pub(super) fn post_turns_stop(&self, req: &Incoming<'_>) -> Answer {
        let body = read_body_limited(req.body_slice(), STOP_BODY_LIMIT).unwrap_or(Value::Null);
        let Some(parsed) = parse_stop_body(&body) else {
            return err_json(
                400,
                "Send all: true, or botIds: the bots whose work to stop.",
            );
        };
        let bot_ids = {
            let store = self.store();
            let ids: Vec<String> = match parsed {
                StopRequest::All => store
                    .bots
                    .iter()
                    .filter_map(|b| get_str(b, "id").map(str::to_owned))
                    .collect(),
                StopRequest::Bots(raw) => {
                    let mut out = Vec::with_capacity(raw.len());
                    let mut seen = HashSet::new();
                    for id in raw {
                        if seen.insert(id.clone()) {
                            out.push(id);
                        }
                    }
                    out
                }
            };
            let missing: Vec<String> = ids
                .iter()
                .filter(|id| store.bot(id).is_none())
                .cloned()
                .collect();
            if !missing.is_empty() {
                return json_answer(
                    404,
                    json!({
                        "error": format!("No such bot: {}.", missing.join(", ")),
                        "missing": missing,
                    }),
                );
            }
            ids
        };
        let stopped = self.stop_bots_work(&bot_ids);
        json_answer(200, json!({ "botIds": bot_ids, "stopped": stopped }))
    }
}
