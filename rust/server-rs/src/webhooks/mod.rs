//! Webhook automations (`server/webhooks.ts`, K210): the store `<dataDir>/webhooks.json`, the
//! person's changes to it, and what a delivery to the receiver does.
//!
//! The manager keeps what the original keeps in memory: the webhooks as read at start (zod's output,
//! in its schema's order) or as made since (in the order the original's object literals give), the
//! delivery receipts, the attempts, the deleted ones a chat Undo can bring back, and the rate
//! windows. Each change is saved as the original saves it: `JSON.stringify(file, null, 2)`, `0600`.
//!
//! Not ported, and answered `NotPorted` where a request needs it: a delivery that starts a task run
//! (the routine queue and the engine), a delivery to a room (rooms), and the routine run receipts a
//! retried delivery is checked against when the place keeps routines (`routines.json`).

pub mod host;
pub mod ingress;
pub mod schema;
pub mod seal;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::js::{self, Obj, get, get_str};
use crate::js_text::number_value;
use schema::{PAYLOAD_FILTER_MAX_FIELDS, TriggerInput};

/// `join(DATA_DIR, "webhooks.json")`.
pub const WEBHOOKS_FILE: &str = "webhooks.json";
const MAX_DELIVERIES: usize = 2_000;
const RESTORE_WINDOW_MS: i64 = 7 * 24 * 60 * 60_000;
const MAX_DELETED: usize = 50;
const MAX_ATTEMPTS: usize = 2_000;
const MAX_EVENT_CHARS: usize = 48_000;
const RATE_WINDOW_MS: i64 = 60_000;
const RATE_LIMIT: usize = 10;
const UNAUTHORIZED_REASON: &str = "Invalid webhook URL or secret";
const UNAUTHORIZED_BURST_MS: i64 = 15 * 60_000;
/// `DEFAULT_MAX_PENDING_RUNS`.
pub const DEFAULT_MAX_PENDING_RUNS: f64 = 3.0;
const UNREADABLE: &str =
    "Saved webhooks could not be read. Repair webhooks.json before changing them.";

/// Why a change or a delivery stops: the original's thrown `{ status, message }`, or something this
/// port does not do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Status(u16, String),
    NotPorted(String),
}

impl Refusal {
    fn status(status: u16, message: impl Into<String>) -> Self {
        Self::Status(status, message.into())
    }
}

/// `botState(botId)`: only whether the bot is missing decides anything here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotState {
    Present,
    Missing,
}

/// What the manager asks of the server around it (`WebhookManagerOptions`).
pub trait Host {
    fn now(&self) -> i64;
    /// `unattendedDispatchState(botId) === "missing"`.
    fn bot_state(&self, bot_id: &str) -> BotState;
    /// `roomMember(botId, groupId)`.
    fn room_member(&self, bot_id: &str, group_id: &str) -> Result<(), Refusal>;
    /// `emit(event)`: the frame every app is sent.
    fn emit(&mut self, frame: Value);
    /// Whether the place keeps routine runs a delivery would have to be checked against
    /// (`findRun`, `pendingRuns`): their store is not ported.
    fn routine_runs_kept(&self) -> bool;
    /// `resolvePostThread(trigger, false)`: the thread a `post` delivery lands in.
    fn post_thread(&mut self, trigger: &Obj) -> Result<Option<String>, String>;
    /// `post(botId, threadId, text)`.
    fn post(&mut self, bot_id: &str, thread_id: &str, text: &str) -> Result<(), String>;
}

/// `WebhookEvent`.
#[derive(Debug, Clone, Default)]
pub struct WebhookEvent {
    pub payload: Option<Value>,
    pub content_type: Option<String>,
    pub event_name: Option<String>,
    pub user_agent: Option<String>,
    pub delivery_id: Option<String>,
}

pub struct WebhookManager {
    file: PathBuf,
    webhooks: Vec<Obj>,
    deliveries: Vec<Obj>,
    attempts: Vec<Obj>,
    deleted: Vec<Obj>,
    rate: HashMap<String, Vec<i64>>,
    /// Saves are refused while set, so an empty state never overwrites an unreadable file.
    unreadable: bool,
}

/// `JSON.stringify(value)` reads an object's keys in JavaScript's order: index-like names first.
pub fn js_ordered(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            auth_rs::js::object_keys(map)
                .into_iter()
                .map(|key| (key.to_owned(), js_ordered(&map[key])))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(js_ordered).collect()),
        other => other.clone(),
    }
}

/// `serializePayload(payload)`.
fn serialize_payload(payload: &Value) -> String {
    let text = match payload {
        Value::String(text) => text.clone(),
        other => js::stringify_pretty_raw(&js_ordered(other)),
    };
    if js::utf16_len(&text) <= MAX_EVENT_CHARS {
        return text;
    }
    format!(
        "{}\n\n[Payload truncated by OpenMausBot]",
        js::slice_utf16(&text, 0, MAX_EVENT_CHARS)
    )
}

/// `previewPayload(payload)`: whitespace runs to one space, trimmed, 2,000 characters.
fn preview_payload(payload: &Value) -> String {
    let mut out = String::new();
    let mut in_space = false;
    for c in serialize_payload(payload).chars() {
        if js::is_ws(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    js::slice_utf16(js::trim(&out), 0, 2_000)
}

fn slice(text: &str, end: usize) -> String {
    js::slice_utf16(text, 0, end)
}

/// `String(event.deliveryId ?? "").trim().slice(0, 200)`.
fn requested_delivery_id(event: &WebhookEvent) -> String {
    slice(js::trim(event.delivery_id.as_deref().unwrap_or("")), 200)
}

fn public_trigger(trigger: &Obj) -> Obj {
    js::without(trigger, &["secretHash", "sealedSecret"])
}

/// `encodeURIComponent`.
pub fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `webhookCredential(baseUrl, endpointId, secret)` (`server/webhook-ingress.ts:231-238`).
pub fn credential(base_url: &str, endpoint_id: &str, secret: &str) -> Value {
    let base = base_url.strip_suffix('/').unwrap_or(base_url);
    let endpoint_url = format!("{base}/hooks/{endpoint_id}");
    json!({
        "endpointUrl": endpoint_url,
        "secret": secret,
        "url": format!("{endpoint_url}/{}", encode_uri_component(secret)),
    })
}

/// What `cleanInput` is given: a create's input, or a patch over a webhook as it is.
#[derive(Debug, Clone, Default)]
struct CleanSource {
    name: String,
    prompt: String,
    bot_id: String,
    run_on: Option<String>,
    delivery: Option<String>,
    /// `typeof input.groupId === "string"`.
    group_id: Option<String>,
    enabled: Option<bool>,
    verification_pending: Option<bool>,
    event_types: Option<Vec<String>>,
    payload_filter: Option<Vec<(String, String)>>,
    max_pending_runs: Option<f64>,
    same_conversation: Option<bool>,
}

impl CleanSource {
    fn from_input(input: TriggerInput) -> Self {
        Self {
            name: input.name.unwrap_or_default(),
            prompt: input.prompt.unwrap_or_default(),
            bot_id: input.bot_id.unwrap_or_default(),
            run_on: input.run_on,
            delivery: input.delivery,
            group_id: input.group_id.flatten(),
            enabled: input.enabled,
            verification_pending: input.verification_pending,
            event_types: input.event_types,
            payload_filter: input.payload_filter.flatten(),
            max_pending_runs: input.max_pending_runs.flatten(),
            same_conversation: input.same_conversation,
        }
    }

    /// The merge of `update` (`server/webhooks.ts:515-529`).
    fn patched(patch: TriggerInput, trigger: &Obj) -> Self {
        let text = |key: &str| get_str(trigger, key).map(str::to_owned);
        let flag = |key: &str| get(trigger, key).and_then(Value::as_bool);
        Self {
            name: patch.name.or_else(|| text("name")).unwrap_or_default(),
            prompt: patch.prompt.or_else(|| text("prompt")).unwrap_or_default(),
            bot_id: patch.bot_id.or_else(|| text("botId")).unwrap_or_default(),
            run_on: patch.run_on.or_else(|| text("runOn")),
            delivery: patch.delivery.or_else(|| text("delivery")),
            group_id: match patch.group_id {
                None => text("groupId"),
                Some(given) => given,
            },
            enabled: patch.enabled.or_else(|| flag("enabled")),
            verification_pending: patch
                .verification_pending
                .or_else(|| flag("verificationPending")),
            event_types: patch.event_types.or_else(|| {
                get(trigger, "eventTypes")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
            }),
            payload_filter: match patch.payload_filter {
                None => get(trigger, "payloadFilter")
                    .and_then(Value::as_object)
                    .map(|filter| {
                        auth_rs::js::object_keys(filter)
                            .into_iter()
                            .map(|key| (key.to_owned(), crate::js_text::to_string(&filter[key])))
                            .collect()
                    }),
                Some(given) => given,
            },
            max_pending_runs: match patch.max_pending_runs {
                None => get(trigger, "maxPendingRuns").and_then(Value::as_f64),
                Some(given) => given,
            },
            same_conversation: patch.same_conversation.or_else(|| flag("sameConversation")),
        }
    }
}

/// `cleanPayloadFilter`: trimmed fields with a value; none left means no filter.
fn clean_payload_filter(filter: Option<&[(String, String)]>) -> Result<Option<Obj>, Refusal> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    let entries: Vec<(String, Value)> = filter
        .iter()
        .map(|(field, value)| {
            (
                slice(js::trim(field), 200),
                Value::String(slice(js::trim(value), 200)),
            )
        })
        .filter(|(field, value)| !field.is_empty() && value.as_str().is_some_and(|v| !v.is_empty()))
        .collect();
    if entries.len() > PAYLOAD_FILTER_MAX_FIELDS {
        return Err(Refusal::status(
            400,
            format!("A payload filter takes at most {PAYLOAD_FILTER_MAX_FIELDS} fields"),
        ));
    }
    Ok((!entries.is_empty()).then(|| schema::js_object(entries)))
}

/// `cleanInput` (`server/webhooks.ts:261-293`), in its key order.
fn clean_input(input: CleanSource) -> Result<Obj, Refusal> {
    let name = slice(js::trim(&input.name), 80);
    let prompt = slice(js::trim(&input.prompt), 20_000);
    let bot_id = js::trim(&input.bot_id).to_owned();
    let run_on = input.run_on.unwrap_or_else(|| "maus".to_owned());
    if name.is_empty() {
        return Err(Refusal::status(400, "Give the webhook a name"));
    }
    if bot_id.is_empty() {
        return Err(Refusal::status(400, "Choose a MAUS"));
    }
    if run_on != "maus" && run_on != "cloud" {
        return Err(Refusal::status(400, "Choose where this webhook runs"));
    }
    let mut event_types: Vec<String> = Vec::new();
    for value in input.event_types.unwrap_or_default() {
        let value = slice(js::trim(&value), 200);
        if !value.is_empty() && !event_types.contains(&value) {
            event_types.push(value);
        }
    }
    event_types.truncate(20);
    let enabled = input.enabled != Some(false);
    let mut clean = Obj::new();
    clean.insert("name".into(), Value::String(name));
    clean.insert("prompt".into(), Value::String(prompt));
    clean.insert("botId".into(), Value::String(bot_id));
    clean.insert("runOn".into(), Value::String(run_on));
    clean.insert("enabled".into(), Value::Bool(enabled));
    clean.insert(
        "verificationPending".into(),
        Value::Bool(!enabled && input.verification_pending == Some(true)),
    );
    if !event_types.is_empty() {
        clean.insert(
            "eventTypes".into(),
            Value::Array(event_types.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(filter) = clean_payload_filter(input.payload_filter.as_deref())? {
        clean.insert("payloadFilter".into(), Value::Object(filter));
    }
    if let Some(delivery) = input.delivery.filter(|delivery| !delivery.is_empty()) {
        clean.insert("delivery".into(), Value::String(delivery));
    }
    let group_id = input
        .group_id
        .as_deref()
        .map(|group| js::trim(group).to_owned())
        .unwrap_or_default();
    if !group_id.is_empty() && get_str(&clean, "delivery") != Some("post") {
        return Err(Refusal::status(
            400,
            "a webhook room is only for delivery \"post\" webhooks",
        ));
    }
    if !group_id.is_empty() {
        clean.insert("groupId".into(), Value::String(group_id));
    }
    if let Some(runs) = input.max_pending_runs {
        clean.insert("maxPendingRuns".into(), number_value(runs));
    }
    if input.same_conversation == Some(true) {
        clean.insert("sameConversation".into(), Value::Bool(true));
    }
    Ok(clean)
}

/// What a delivery's receipt says (`WebhookReceiveResult`), in the original's key order.
pub type Receipt = Obj;

impl WebhookManager {
    /// Reads `<data_dir>/webhooks.json` as the constructor does (`server/webhooks.ts:392-416`).
    pub fn open(data_dir: &Path, now: i64) -> Self {
        let file = data_dir.join(WEBHOOKS_FILE);
        let mut manager = Self {
            file,
            webhooks: Vec::new(),
            deliveries: Vec::new(),
            attempts: Vec::new(),
            deleted: Vec::new(),
            rate: HashMap::new(),
            unreadable: false,
        };
        let read = match std::fs::read(&manager.file) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
                crate::js_text::json_parse(text)
                    .as_ref()
                    .and_then(schema::webhook_file)
                    .ok_or(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return manager,
            Err(_) => Err(()),
        };
        match read {
            Ok(file) => {
                manager.webhooks = file.webhooks;
                manager.deliveries = last(file.deliveries, MAX_DELIVERIES);
                manager.attempts = last(file.attempts, MAX_ATTEMPTS);
                manager.deleted = file
                    .deleted
                    .into_iter()
                    .filter(|entry| entry_at(entry) >= (now - RESTORE_WINDOW_MS) as f64)
                    .collect();
            }
            Err(()) => {
                manager.unreadable = true;
                eprintln!(
                    "webhooks: ignoring unreadable {}: the file does not hold saved webhooks",
                    manager.file.display()
                );
            }
        }
        manager
    }

    fn dir(&self) -> &Path {
        self.file.parent().unwrap_or_else(|| Path::new("."))
    }

    /// `list()`.
    pub fn list(&self) -> Vec<Obj> {
        self.webhooks.iter().map(public_trigger).collect()
    }

    /// `listAttempts()`.
    pub fn list_attempts(&self) -> Vec<Obj> {
        self.attempts.clone()
    }

    /// Whether any webhook (kept or deleted in the last week) belongs to `bot_id`.
    pub fn holds_bot(&self, bot_id: &str) -> bool {
        self.webhooks
            .iter()
            .any(|trigger| get_str(trigger, "botId") == Some(bot_id))
            || self
                .deleted
                .iter()
                .any(|entry| deleted_bot(entry) == Some(bot_id))
    }

    fn find(&self, id: &str) -> Option<usize> {
        self.webhooks
            .iter()
            .position(|trigger| get_str(trigger, "id") == Some(id))
    }

    fn find_endpoint(&self, endpoint_id: &str) -> Option<usize> {
        self.webhooks
            .iter()
            .position(|trigger| get_str(trigger, "endpointId") == Some(endpoint_id))
    }

    fn assert_writable(&self) -> Result<(), Refusal> {
        if self.unreadable {
            return Err(Refusal::status(503, UNREADABLE));
        }
        Ok(())
    }

    fn save(&self) -> Result<(), Refusal> {
        if self.unreadable {
            return Ok(());
        }
        let list = |items: &[Obj]| Value::Array(items.iter().cloned().map(Value::Object).collect());
        let file = json!({
            "version": 1,
            "webhooks": list(&self.webhooks),
            "deliveries": list(&self.deliveries),
            "attempts": list(&self.attempts),
            "deleted": list(&self.deleted),
        });
        std::fs::create_dir_all(self.dir())
            .map_err(|error| Refusal::status(500, error.to_string()))?;
        crate::store::write_atomic(&self.file, &js::stringify_pretty(&file))
            .map_err(|error| Refusal::status(500, error))
    }

    fn emit_trigger(host: &mut dyn Host, trigger: &Obj) {
        host.emit(json!({ "kind": "webhook", "webhook": Value::Object(public_trigger(trigger)) }));
    }

    fn room_check(host: &dyn Host, clean: &Obj) -> Result<(), Refusal> {
        if let Some(group_id) = get_str(clean, "groupId") {
            host.room_member(get_str(clean, "botId").unwrap_or(""), group_id)?;
        }
        Ok(())
    }

    /// `create(input)`: the new webhook and its secret.
    pub fn create(&mut self, input: &Value, host: &mut dyn Host) -> Result<(Obj, String), Refusal> {
        self.assert_writable()?;
        let parsed =
            schema::parse_trigger(input, false).map_err(|issue| Refusal::status(400, issue))?;
        let clean = clean_input(CleanSource::from_input(parsed))?;
        if host.bot_state(get_str(&clean, "botId").unwrap_or("")) == BotState::Missing {
            return Err(Refusal::status(400, "That MAUS no longer exists"));
        }
        Self::room_check(host, &clean)?;
        let now = host.now();
        let secret = seal::new_secret().map_err(|error| Refusal::status(500, error))?;
        let endpoint_id = seal::new_endpoint_id().map_err(|error| Refusal::status(500, error))?;
        let mut trigger = Obj::new();
        trigger.insert("id".into(), Value::String(uuid::Uuid::new_v4().to_string()));
        trigger.insert("endpointId".into(), Value::String(endpoint_id));
        js::assign(&mut trigger, &clean);
        trigger.insert(
            "secretHash".into(),
            Value::String(seal::hash_secret(&secret)),
        );
        let sealed =
            seal::seal(self.dir(), &secret).map_err(|error| Refusal::status(500, error))?;
        trigger.insert("sealedSecret".into(), Value::String(sealed));
        trigger.insert("createdAt".into(), Value::from(now));
        trigger.insert("updatedAt".into(), Value::from(now));
        trigger.insert("deliveryCount".into(), Value::from(0));
        self.webhooks.insert(0, trigger.clone());
        self.save()?;
        Self::emit_trigger(host, &trigger);
        Ok((public_trigger(&trigger), secret))
    }

    /// `update(id, value)`: none when no webhook has that id.
    pub fn update(
        &mut self,
        id: &str,
        value: &Value,
        host: &mut dyn Host,
    ) -> Result<Option<Obj>, Refusal> {
        self.assert_writable()?;
        let Some(at) = self.find(id) else {
            return Ok(None);
        };
        let patch =
            schema::parse_trigger(value, true).map_err(|issue| Refusal::status(400, issue))?;
        let pausing = patch.enabled == Some(false);
        let clean = clean_input(CleanSource::patched(patch, &self.webhooks[at]))?;
        if host.bot_state(get_str(&clean, "botId").unwrap_or("")) == BotState::Missing {
            return Err(Refusal::status(400, "That MAUS no longer exists"));
        }
        Self::room_check(host, &clean)?;
        if pausing && host.routine_runs_kept() {
            return Err(Refusal::NotPorted(
                "cancelling a paused webhook's queued runs (the routine queue)".to_owned(),
            ));
        }
        let now = host.now();
        let trigger = &mut self.webhooks[at];
        js::assign(trigger, &clean);
        trigger.insert("updatedAt".into(), Value::from(now));
        if !clean.contains_key("eventTypes") {
            js::delete(trigger, "eventTypes");
        }
        for key in [
            "payloadFilter",
            "groupId",
            "maxPendingRuns",
            "sameConversation",
        ] {
            if !clean.contains_key(key) {
                js::delete(trigger, key);
            }
        }
        // `cancelQueued` when paused: with no routine runs kept, none is queued.
        let trigger = trigger.clone();
        self.save()?;
        Self::emit_trigger(host, &trigger);
        Ok(Some(public_trigger(&trigger)))
    }

    /// `remove(id)`.
    pub fn remove(&mut self, id: &str, host: &mut dyn Host) -> Result<bool, Refusal> {
        self.assert_writable()?;
        let Some(at) = self.find(id) else {
            return Ok(false);
        };
        if host.routine_runs_kept() {
            return Err(Refusal::NotPorted(
                "cancelling a deleted webhook's queued runs (the routine queue)".to_owned(),
            ));
        }
        let now = host.now();
        let trigger = self.webhooks.remove(at);
        let endpoint = get_str(&trigger, "endpointId").unwrap_or("").to_owned();
        let mut deleted: Vec<Obj> = std::mem::take(&mut self.deleted)
            .into_iter()
            .filter(|entry| {
                entry_at(entry) >= (now - RESTORE_WINDOW_MS) as f64 && deleted_id(entry) != Some(id)
            })
            .collect();
        let mut entry = Obj::new();
        entry.insert("at".into(), Value::from(now));
        entry.insert("webhook".into(), Value::Object(trigger));
        deleted.push(entry);
        self.deleted = last(deleted, MAX_DELETED);
        let prefix = format!("{endpoint}:");
        self.deliveries
            .retain(|delivery| !get_str(delivery, "key").unwrap_or("").starts_with(&prefix));
        self.attempts
            .retain(|attempt| get_str(attempt, "webhookId") != Some(id));
        self.rate.remove(&endpoint);
        self.save()?;
        host.emit(json!({ "kind": "webhook.deleted", "webhookId": id }));
        Ok(true)
    }

    /// `rotateSecret(id)`.
    pub fn rotate_secret(
        &mut self,
        id: &str,
        host: &mut dyn Host,
    ) -> Result<Option<(Obj, String)>, Refusal> {
        self.assert_writable()?;
        let Some(at) = self.find(id) else {
            return Ok(None);
        };
        let secret = seal::new_secret().map_err(|error| Refusal::status(500, error))?;
        let hash = seal::hash_secret(&secret);
        let sealed =
            seal::seal(self.dir(), &secret).map_err(|error| Refusal::status(500, error))?;
        let now = host.now();
        let trigger = &mut self.webhooks[at];
        trigger.insert("secretHash".into(), Value::String(hash));
        trigger.insert("sealedSecret".into(), Value::String(sealed));
        trigger.insert("updatedAt".into(), Value::from(now));
        let trigger = trigger.clone();
        self.save()?;
        Self::emit_trigger(host, &trigger);
        Ok(Some((public_trigger(&trigger), secret)))
    }

    /// `currentSecret(id, false)`: the webhook, and the secret its address carries when it is kept.
    pub fn current_secret(&self, id: &str) -> Option<(Obj, Option<String>)> {
        let trigger = &self.webhooks[self.find(id)?];
        let kept = seal::unseal(
            self.dir(),
            get_str(trigger, "sealedSecret"),
            get_str(trigger, "secretHash").unwrap_or(""),
        );
        Some((public_trigger(trigger), kept))
    }

    /// `removeForBot(botId)`: a deleted bot's webhooks go with it, for good.
    pub fn remove_for_bot(&mut self, bot_id: &str, host: &mut dyn Host) -> Result<(), Refusal> {
        if !self.holds_bot(bot_id) {
            return Ok(());
        }
        self.assert_writable()?;
        let (gone, kept): (Vec<Obj>, Vec<Obj>) = std::mem::take(&mut self.webhooks)
            .into_iter()
            .partition(|trigger| get_str(trigger, "botId") == Some(bot_id));
        self.webhooks = kept;
        let ids: Vec<String> = gone
            .iter()
            .filter_map(|trigger| get_str(trigger, "id").map(str::to_owned))
            .collect();
        let endpoints: Vec<String> = gone
            .iter()
            .map(|trigger| format!("{}:", get_str(trigger, "endpointId").unwrap_or("")))
            .collect();
        self.deleted
            .retain(|entry| deleted_bot(entry) != Some(bot_id));
        self.attempts.retain(|attempt| {
            !ids.iter()
                .any(|id| get_str(attempt, "webhookId") == Some(id.as_str()))
        });
        self.deliveries.retain(|delivery| {
            let key = get_str(delivery, "key").unwrap_or("");
            !endpoints
                .iter()
                .any(|prefix| key.starts_with(prefix.as_str()))
        });
        for trigger in &gone {
            self.rate
                .remove(get_str(trigger, "endpointId").unwrap_or(""));
        }
        self.save()?;
        for id in ids {
            host.emit(json!({ "kind": "webhook.deleted", "webhookId": id }));
        }
        Ok(())
    }

    /// `authorize(endpointId, secret)`.
    pub fn authorize(&self, endpoint_id: &str, secret: &str) -> bool {
        self.find_endpoint(endpoint_id).is_some_and(|at| {
            seal::secret_matches(
                secret,
                get_str(&self.webhooks[at], "secretHash").unwrap_or(""),
            )
        })
    }

    fn build_attempt(
        trigger: &Obj,
        event: &WebhookEvent,
        details: Attempt,
        id: Option<String>,
        now: i64,
    ) -> Obj {
        let mut attempt = Obj::new();
        attempt.insert(
            "id".into(),
            Value::String(id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string())),
        );
        attempt.insert(
            "webhookId".into(),
            Value::String(get_str(trigger, "id").unwrap_or("").to_owned()),
        );
        attempt.insert("receivedAt".into(), Value::from(now));
        attempt.insert("outcome".into(), Value::String(details.outcome.to_owned()));
        attempt.insert("statusCode".into(), Value::from(details.status));
        if let Some(name) = event.event_name.as_deref().filter(|name| !name.is_empty()) {
            attempt.insert("eventName".into(), Value::String(slice(name, 200)));
        }
        if let Some(payload) = &event.payload {
            attempt.insert("preview".into(), Value::String(preview_payload(payload)));
        }
        if let Some(delivery) = details.delivery_id.filter(|id| !id.is_empty()) {
            attempt.insert("deliveryId".into(), Value::String(slice(&delivery, 200)));
        }
        if let Some(run) = details.run_id.filter(|id| !id.is_empty()) {
            attempt.insert("runId".into(), Value::String(run));
        }
        if let Some(thread) = details.thread_id.filter(|id| !id.is_empty()) {
            attempt.insert("threadId".into(), Value::String(thread));
        }
        if let Some(reason) = details.reason.filter(|reason| !reason.is_empty()) {
            attempt.insert("reason".into(), Value::String(reason));
        }
        attempt
    }

    fn append_attempt(
        &mut self,
        at: usize,
        event: &WebhookEvent,
        details: Attempt,
        host: &mut dyn Host,
    ) -> Obj {
        let attempt = Self::build_attempt(&self.webhooks[at], event, details, None, host.now());
        self.attempts.push(attempt.clone());
        if self.attempts.len() > MAX_ATTEMPTS {
            let excess = self.attempts.len() - MAX_ATTEMPTS;
            self.attempts.drain(..excess);
        }
        host.emit(json!({ "kind": "webhook.attempt", "attempt": Value::Object(attempt.clone()) }));
        attempt
    }

    /// `recordUnauthorized(endpointId, event)`: one rolling record per burst, saved with the next
    /// real change.
    pub fn record_unauthorized(
        &mut self,
        endpoint_id: &str,
        event: &WebhookEvent,
        host: &mut dyn Host,
    ) -> Option<Obj> {
        let at = self.find_endpoint(endpoint_id)?;
        let details = |count: f64| Attempt {
            outcome: "rejected",
            status: 401,
            reason: Some(if count > 1.0 {
                format!(
                    "{UNAUTHORIZED_REASON} ({} requests)",
                    crate::js_text::number_string(count)
                )
            } else {
                UNAUTHORIZED_REASON.to_owned()
            }),
            delivery_id: event.delivery_id.clone(),
            ..Attempt::default()
        };
        let id = get_str(&self.webhooks[at], "id").unwrap_or("").to_owned();
        let now = host.now();
        let burst = self
            .attempts
            .iter()
            .rposition(|attempt| get_str(attempt, "webhookId") == Some(id.as_str()));
        let continues = burst.is_some_and(|index| {
            let attempt = &self.attempts[index];
            get_str(attempt, "outcome") == Some("rejected")
                && get(attempt, "statusCode").and_then(Value::as_f64) == Some(401.0)
                && now as f64
                    - get(attempt, "receivedAt")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                    <= UNAUTHORIZED_BURST_MS as f64
        });
        let Some(index) = burst.filter(|_| continues) else {
            return Some(self.append_attempt(at, event, details(1.0), host));
        };
        let counted = get_str(&self.attempts[index], "reason")
            .and_then(burst_count)
            .unwrap_or(1.0);
        let burst_id = get_str(&self.attempts[index], "id").map(str::to_owned);
        let attempt = Self::build_attempt(
            &self.webhooks[at],
            event,
            details(counted + 1.0),
            burst_id,
            now,
        );
        self.attempts[index] = attempt.clone();
        host.emit(json!({ "kind": "webhook.attempt", "attempt": Value::Object(attempt.clone()) }));
        Some(attempt)
    }

    /// `recordRejected(endpointId, statusCode, reason, event)`.
    pub fn record_rejected(
        &mut self,
        endpoint_id: &str,
        status: u16,
        reason: &str,
        event: &WebhookEvent,
        host: &mut dyn Host,
    ) -> Result<Option<Obj>, Refusal> {
        let Some(at) = self.find_endpoint(endpoint_id) else {
            return Ok(None);
        };
        self.record_rejected_at(at, status, reason, event, host)
            .map(Some)
    }

    fn record_rejected_at(
        &mut self,
        at: usize,
        status: u16,
        reason: &str,
        event: &WebhookEvent,
        host: &mut dyn Host,
    ) -> Result<Obj, Refusal> {
        let details = Attempt {
            outcome: "rejected",
            status,
            reason: Some(slice(reason, 500)),
            delivery_id: event.delivery_id.clone(),
            ..Attempt::default()
        };
        let attempt = self.append_attempt(at, event, details, host);
        self.save()?;
        Ok(attempt)
    }

    /// `test(id, payload)`: the person's own Run now. None when no webhook has that id.
    pub fn test(
        &mut self,
        id: &str,
        payload: Value,
        host: &mut dyn Host,
    ) -> Result<Option<Receipt>, Refusal> {
        let Some(at) = self.find(id) else {
            return Ok(None);
        };
        let trigger = &self.webhooks[at];
        if get_str(trigger, "delivery") == Some("post") && get_str(trigger, "groupId").is_some() {
            return Err(Refusal::status(
                400,
                "a room webhook posts through its webhook URL, not the test button",
            ));
        }
        let event_name = get(trigger, "eventTypes")
            .and_then(Value::as_array)
            .and_then(|types| types.first())
            .and_then(Value::as_str)
            .unwrap_or("openmaus.test")
            .to_owned();
        let event = WebhookEvent {
            payload: Some(payload),
            content_type: Some("application/json".to_owned()),
            event_name: Some(event_name),
            user_agent: Some("OpenMausBot webhook tester".to_owned()),
            delivery_id: Some(format!("test-{}", uuid::Uuid::new_v4())),
        };
        self.dispatch(at, &event, true, host).map(Some)
    }

    /// `receive(endpointId, secret, event)`, after `authorize` let it in.
    pub fn receive(
        &mut self,
        endpoint_id: &str,
        secret: &str,
        event: &WebhookEvent,
        host: &mut dyn Host,
    ) -> Result<Receipt, Refusal> {
        let Some(at) = self.find_endpoint(endpoint_id).filter(|at| {
            seal::secret_matches(
                secret,
                get_str(&self.webhooks[*at], "secretHash").unwrap_or(""),
            )
        }) else {
            return Err(Refusal::status(401, "Invalid webhook URL or secret"));
        };
        let trigger = &self.webhooks[at];
        if js::get_bool(trigger, "verificationPending") && !js::get_bool(trigger, "enabled") {
            return self.capture_verification(at, event, host);
        }
        if get_str(trigger, "delivery") == Some("post") && get_str(trigger, "groupId").is_some() {
            return Err(Refusal::NotPorted(
                "a webhook delivery that posts to a room".to_owned(),
            ));
        }
        match self.dispatch(at, event, false, host) {
            Err(Refusal::Status(status, message)) => {
                // `rejectAttempt`: the thrown status, recorded with the event.
                if let Some(at) = self.find_endpoint(endpoint_id) {
                    self.record_rejected_at(at, status, &message, event, host)?;
                }
                Err(Refusal::Status(status, message))
            }
            other => other,
        }
    }

    /// `admit` and `dispatch` (`server/webhooks.ts:677-728, 795-851`) for a run or a thread post.
    fn dispatch(
        &mut self,
        at: usize,
        event: &WebhookEvent,
        by_person: bool,
        host: &mut dyn Host,
    ) -> Result<Receipt, Refusal> {
        let now = host.now();
        let trigger = self.webhooks[at].clone();
        if !js::get_bool(&trigger, "enabled") && !by_person {
            return Err(Refusal::status(409, "This webhook is paused"));
        }
        if host.bot_state(get_str(&trigger, "botId").unwrap_or("")) == BotState::Missing {
            return Err(Refusal::status(410, "The assigned MAUS no longer exists"));
        }
        let allowed: Vec<&str> = get(&trigger, "eventTypes")
            .and_then(Value::as_array)
            .map(|types| types.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let event_name = event.event_name.as_deref().filter(|name| !name.is_empty());
        if !allowed.is_empty() && !event_name.is_some_and(|name| allowed.contains(&name)) {
            let reason = match event_name {
                Some(name) => format!("Event type \u{201c}{name}\u{201d} is not enabled"),
                None => "Event type is missing".to_owned(),
            };
            return self.ignore(at, event, reason, host);
        }
        if !by_person
            && let Some(field) = unmatched_payload_field(
                get(&trigger, "payloadFilter").and_then(Value::as_object),
                event.payload.as_ref().unwrap_or(&Value::Null),
            )
        {
            return self.ignore(
                at,
                event,
                format!("Field \u{201c}{field}\u{201d} does not match the payload filter"),
                host,
            );
        }
        let requested = requested_delivery_id(event);
        let endpoint = get_str(&trigger, "endpointId").unwrap_or("").to_owned();
        if !requested.is_empty() {
            if host.routine_runs_kept() {
                return Err(Refusal::NotPorted(
                    "checking a webhook delivery against the routine runs this place keeps"
                        .to_owned(),
                ));
            }
            let key = format!("{endpoint}:{requested}");
            if let Some(duplicate) = self
                .deliveries
                .iter()
                .find(|delivery| get_str(delivery, "key") == Some(key.as_str()))
                .cloned()
            {
                let destination = match get_str(&duplicate, "threadId") {
                    Some(thread) => ("threadId", thread.to_owned()),
                    None => (
                        "runId",
                        get_str(&duplicate, "runId").unwrap_or("").to_owned(),
                    ),
                };
                let mut details = Attempt {
                    outcome: "duplicate",
                    status: 202,
                    delivery_id: Some(requested.clone()),
                    reason: Some("Duplicate delivery ignored".to_owned()),
                    ..Attempt::default()
                };
                if destination.0 == "threadId" {
                    details.thread_id = Some(destination.1.clone());
                } else {
                    details.run_id = Some(destination.1.clone());
                }
                self.append_attempt(at, event, details, host);
                self.save()?;
                let mut receipt = Obj::new();
                receipt.insert(destination.0.into(), Value::String(destination.1));
                receipt.insert("deliveryId".into(), Value::String(requested));
                receipt.insert("duplicate".into(), Value::Bool(true));
                return Ok(receipt);
            }
        }
        if host.routine_runs_kept() {
            return Err(Refusal::NotPorted(
                "counting a webhook's unfinished runs in the routine runs this place keeps"
                    .to_owned(),
            ));
        }
        // No webhook run is ever queued by this port: none is unfinished.
        let max_pending = get(&trigger, "maxPendingRuns")
            .and_then(Value::as_f64)
            .unwrap_or(DEFAULT_MAX_PENDING_RUNS);
        if 0.0 >= max_pending {
            return Err(Refusal::status(
                429,
                format!(
                    "This webhook already has 0 unfinished tasks (its limit is {}). Retry after one finishes, or raise \"Unfinished tasks at once\" in the webhook's settings.",
                    crate::js_text::number_string(max_pending)
                ),
            ));
        }
        let recent: Vec<i64> = self
            .rate
            .get(&endpoint)
            .map(|times| {
                times
                    .iter()
                    .copied()
                    .filter(|at| now - at < RATE_WINDOW_MS)
                    .collect()
            })
            .unwrap_or_default();
        if recent.len() >= RATE_LIMIT {
            return Err(Refusal::status(429, "Webhook rate limit exceeded"));
        }
        if get_str(&trigger, "delivery") != Some("post") {
            return Err(Refusal::NotPorted(
                "a webhook delivery that starts a task run".to_owned(),
            ));
        }
        let mut recent = recent;
        recent.push(now);
        self.rate.insert(endpoint.clone(), recent);
        let delivery_id = if requested.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            requested
        };
        self.post(at, event, &delivery_id, now, host)
    }

    /// The `post` branch of `dispatch`: the text lands in the webhook's own thread, no task runs.
    fn post(
        &mut self,
        at: usize,
        event: &WebhookEvent,
        delivery_id: &str,
        now: i64,
        host: &mut dyn Host,
    ) -> Result<Receipt, Refusal> {
        let thread_id = host
            .post_thread(&self.webhooks[at])
            .map_err(|error| Refusal::status(500, error))?
            .filter(|thread| !thread.is_empty())
            .ok_or_else(|| {
                Refusal::status(
                    503,
                    "This server could not resolve a destination thread for this delivery",
                )
            })?;
        {
            let trigger = &mut self.webhooks[at];
            if get_str(trigger, "resultsThreadId") != Some(thread_id.as_str()) {
                trigger.insert("resultsThreadId".into(), Value::String(thread_id.clone()));
                trigger.insert("updatedAt".into(), Value::from(now));
            }
        }
        let payload = event.payload.clone().unwrap_or(Value::Null);
        let text = match payload.get("text").and_then(Value::as_str) {
            Some(text) if !js::trim(text).is_empty() => text.to_owned(),
            _ => serialize_payload(&payload),
        };
        let bot_id = get_str(&self.webhooks[at], "botId")
            .unwrap_or("")
            .to_owned();
        host.post(&bot_id, &thread_id, &slice(&text, 20_000))
            .map_err(|error| Refusal::status(500, error))?;
        let mut receipt = Obj::new();
        receipt.insert(
            "key".into(),
            Value::String(format!(
                "{}:{delivery_id}",
                get_str(&self.webhooks[at], "endpointId").unwrap_or("")
            )),
        );
        receipt.insert("runId".into(), Value::String("post".to_owned()));
        receipt.insert("at".into(), Value::from(now));
        self.deliveries.push(receipt);
        if self.deliveries.len() > MAX_DELIVERIES {
            let excess = self.deliveries.len() - MAX_DELIVERIES;
            self.deliveries.drain(..excess);
        }
        {
            let trigger = &mut self.webhooks[at];
            trigger.insert("lastReceivedAt".into(), Value::from(now));
            let count = get(trigger, "deliveryCount")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            trigger.insert("deliveryCount".into(), number_value(count + 1.0));
            trigger.insert("updatedAt".into(), Value::from(now));
        }
        self.append_attempt(
            at,
            event,
            Attempt {
                outcome: "accepted",
                status: 202,
                delivery_id: Some(delivery_id.to_owned()),
                reason: Some("Posted to chat (no task run)".to_owned()),
                ..Attempt::default()
            },
            host,
        );
        self.save()?;
        let trigger = self.webhooks[at].clone();
        Self::emit_trigger(host, &trigger);
        let mut result = Obj::new();
        result.insert("deliveryId".into(), Value::String(delivery_id.to_owned()));
        result.insert("duplicate".into(), Value::Bool(false));
        Ok(result)
    }

    fn ignore(
        &mut self,
        at: usize,
        event: &WebhookEvent,
        reason: String,
        host: &mut dyn Host,
    ) -> Result<Receipt, Refusal> {
        let delivery_id = Some(requested_delivery_id(event))
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        self.append_attempt(
            at,
            event,
            Attempt {
                outcome: "ignored",
                status: 202,
                delivery_id: Some(delivery_id.clone()),
                reason: Some(reason),
                ..Attempt::default()
            },
            host,
        );
        self.save()?;
        let mut receipt = Obj::new();
        receipt.insert("deliveryId".into(), Value::String(delivery_id));
        receipt.insert("duplicate".into(), Value::Bool(false));
        receipt.insert("ignored".into(), Value::Bool(true));
        Ok(receipt)
    }

    /// `captureVerification`: a paused webhook waiting for its first event keeps a sample of it.
    fn capture_verification(
        &mut self,
        at: usize,
        event: &WebhookEvent,
        host: &mut dyn Host,
    ) -> Result<Receipt, Refusal> {
        let received_at = host.now();
        let delivery_id = Some(requested_delivery_id(event))
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut sample = Obj::new();
        sample.insert("receivedAt".into(), Value::from(received_at));
        sample.insert(
            "preview".into(),
            Value::String(preview_payload(
                event.payload.as_ref().unwrap_or(&Value::Null),
            )),
        );
        if let Some(name) = event.event_name.as_deref().filter(|name| !name.is_empty()) {
            sample.insert("eventName".into(), Value::String(slice(name, 200)));
        }
        if let Some(kind) = event
            .content_type
            .as_deref()
            .filter(|kind| !kind.is_empty())
        {
            sample.insert("contentType".into(), Value::String(slice(kind, 200)));
        }
        {
            let trigger = &mut self.webhooks[at];
            trigger.insert("verificationPending".into(), Value::Bool(false));
            trigger.insert("verifiedAt".into(), Value::from(received_at));
            trigger.insert("lastReceivedAt".into(), Value::from(received_at));
            trigger.insert("updatedAt".into(), Value::from(received_at));
            trigger.insert("verificationSample".into(), Value::Object(sample));
        }
        self.append_attempt(
            at,
            event,
            Attempt {
                outcome: "captured",
                status: 202,
                delivery_id: Some(delivery_id.clone()),
                reason: Some(
                    "Test event captured; enable the webhook to start MAUS tasks".to_owned(),
                ),
                ..Attempt::default()
            },
            host,
        );
        self.save()?;
        let trigger = self.webhooks[at].clone();
        Self::emit_trigger(host, &trigger);
        let mut receipt = Obj::new();
        receipt.insert("deliveryId".into(), Value::String(delivery_id));
        receipt.insert("duplicate".into(), Value::Bool(false));
        receipt.insert("captured".into(), Value::Bool(true));
        Ok(receipt)
    }
}

/// `AttemptDetails`.
#[derive(Debug, Clone, Default)]
struct Attempt {
    outcome: &'static str,
    status: u16,
    delivery_id: Option<String>,
    run_id: Option<String>,
    thread_id: Option<String>,
    reason: Option<String>,
}

/// `/\((\d+) requests\)$/.exec(reason)?.[1]`, as a number.
fn burst_count(reason: &str) -> Option<f64> {
    let rest = reason.strip_suffix(" requests)")?;
    let open = rest.rfind('(')?;
    let digits = &rest[open + 1..];
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse::<f64>().ok())
        .flatten()
}

fn entry_at(entry: &Obj) -> f64 {
    get(entry, "at").and_then(Value::as_f64).unwrap_or(0.0)
}

fn deleted_webhook(entry: &Obj) -> Option<&Obj> {
    get(entry, "webhook").and_then(Value::as_object)
}

fn deleted_id(entry: &Obj) -> Option<&str> {
    deleted_webhook(entry).and_then(|webhook| get_str(webhook, "id"))
}

fn deleted_bot(entry: &Obj) -> Option<&str> {
    deleted_webhook(entry).and_then(|webhook| get_str(webhook, "botId"))
}

fn last(mut items: Vec<Obj>, keep: usize) -> Vec<Obj> {
    if items.len() > keep {
        items.drain(..items.len() - keep);
    }
    items
}

/// Every value at a dotted path; a list along the way is searched item by item unless the step is
/// its index (`valuesAt`).
fn values_at<'a>(node: &'a Value, path: &[&str], out: &mut Vec<&'a Value>) {
    let Some((step, rest)) = path.split_first() else {
        match node {
            Value::Array(items) => out.extend(items.iter()),
            other => out.push(other),
        }
        return;
    };
    match node {
        Value::Array(items) => {
            if !step.is_empty() && step.bytes().all(|b| b.is_ascii_digit()) {
                // `node[Number(step)]`: past the end it is `undefined`, which nothing matches.
                if let Some(item) = step
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| items.get(index))
                {
                    values_at(item, rest, out);
                }
            } else {
                for item in items {
                    values_at(item, path, out);
                }
            }
        }
        Value::Object(map) => {
            if let Some(value) = map.get(*step) {
                values_at(value, rest, out);
            }
        }
        _ => {}
    }
}

/// `unmatchedPayloadField(filter, payload)`: the first field the payload does not match.
pub fn unmatched_payload_field(filter: Option<&Obj>, payload: &Value) -> Option<String> {
    let filter = filter?;
    for field in auth_rs::js::object_keys(filter) {
        let want = crate::js_text::to_string(&filter[field]);
        let want = js::trim(&want).to_lowercase();
        let path: Vec<&str> = field.split('.').collect();
        let mut found = Vec::new();
        values_at(payload, &path, &mut found);
        let matched = found.into_iter().any(|value| {
            matches!(
                value,
                Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
            ) && js::trim(&crate::js_text::to_string(value)).to_lowercase() == want
        });
        if !matched {
            return Some(field.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests;
