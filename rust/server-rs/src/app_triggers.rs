//! App-event automations (`server/app-triggers.ts`, `server/app-trigger-host.ts`): the store
//! `<dataDir>/app-triggers.json` and what the person's routes do with it.
//!
//! Their events come from OpenMausBot's connected-apps service, which this port never calls. Where
//! the service is not there (no managed access, the owner's own Composio key, or it switched off),
//! the original answers without it, and so does this module. Where it is there, a request that would
//! call it is answered `NotPorted`, as is anything that queues a run (the routine queue).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::js::{self, Obj, get, get_str};
use crate::webhooks::js_ordered;
use crate::webhooks::schema::{Reader, flag, int, list, number, options, string, text, text_min1};

/// `join(DATA_DIR, "app-triggers.json")`.
pub const APP_TRIGGERS_FILE: &str = "app-triggers.json";
const MAX_ATTEMPTS: usize = 2_000;
const MAX_DELETED: usize = 50;
const RESTORE_WINDOW_MS: i64 = 7 * 24 * 60 * 60_000;
const NAME_MAX: usize = 80;
const PROMPT_MAX: usize = 20_000;
/// `APP_FILTER_MAX` (`packages/phone-protocol/src/app-triggers.ts:153`).
const APP_FILTER_MAX: usize = 200;
const UNREADABLE: &str =
    "Saved app automations could not be read. Repair app-triggers.json before changing them.";
/// `BrokerError` of a call made with no access (`server/app-trigger-broker.ts:101`).
const NO_ACCESS: &str = "The connected-apps service is not set up on this computer";

/// `service()` of `createAppTriggerHost` (`server/app-trigger-host.ts:66-71`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Service {
    /// The managed service is reachable: its calls are not ported.
    Managed,
    /// `{ available: false, reason }`.
    Unavailable(&'static str),
    /// Reading the access throws (a malformed `OMB_COMPOSIO_BROKER_TOKEN`): the message.
    Fails(String),
}

impl Service {
    /// What the place's `config.json` (`composio.apiKey`) and the environment say.
    pub fn for_place(data_dir: &Path, env: &HashMap<String, String>) -> Self {
        let saved = std::fs::read_to_string(data_dir.join("config.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|config| {
                config
                    .get("composio")?
                    .get("apiKey")?
                    .as_str()
                    .map(str::to_owned)
            });
        Self::from_config(saved.as_deref(), env)
    }

    /// What the server's config and environment say (`composio.connectionMode(cfg)`,
    /// `managedComposioBrokerOff()`, `brokerAccess()`).
    pub fn from_config(composio_api_key: Option<&str>, env: &HashMap<String, String>) -> Self {
        // `loadConfig`: `COMPOSIO_API_KEY`, when set at all, takes the saved key's place.
        let key = env
            .get("COMPOSIO_API_KEY")
            .map(String::as_str)
            .or(composio_api_key);
        if key.is_some_and(|key| !js::trim(key).is_empty()) {
            return Self::Unavailable("self-hosted");
        }
        let off = env.get("OMB_COMPOSIO_BROKER").is_some_and(|value| {
            matches!(
                js::trim(value).to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            )
        });
        if off {
            return Self::Unavailable("off");
        }
        let url = env.get("OMB_COMPOSIO_BROKER_URL").map(|url| js::trim(url));
        let token = env
            .get("OMB_COMPOSIO_BROKER_TOKEN")
            .map(|token| js::trim(token));
        match (url, token) {
            (Some(url), Some(token)) if !url.is_empty() && !token.is_empty() => {
                let valid = token.len() == 64
                    && token
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
                if valid {
                    Self::Managed
                } else {
                    Self::Fails("The connected-apps service token is invalid".to_owned())
                }
            }
            _ => Self::Unavailable("unavailable"),
        }
    }

    /// `manager.service()`, or the error it throws.
    fn json(&self) -> Result<Value, Failure> {
        match self {
            Self::Managed => Err(Failure::NotPorted(
                "the connected-apps service's usage, which only the service says".to_owned(),
            )),
            Self::Unavailable(reason) => Ok(json!({ "available": false, "reason": reason })),
            Self::Fails(message) => Err(Failure::Status(400, message.clone())),
        }
    }

    /// `serviceOutOfReach()`: the owner's own key, or the service switched off.
    fn out_of_reach(&self) -> Result<bool, String> {
        match self {
            Self::Unavailable(reason) => Ok(*reason != "unavailable"),
            Self::Managed => Ok(false),
            Self::Fails(message) => Err(message.clone()),
        }
    }

    /// `assertAvailable()`.
    fn assert_available(&self) -> Result<(), Failure> {
        match self {
            Self::Managed => Err(Failure::NotPorted(
                "a change that calls the connected-apps service".to_owned(),
            )),
            Self::Unavailable("self-hosted") => Err(Failure::Status(
                409,
                "App events need OpenMausBot's connected apps. This server uses its own Composio key, so it cannot watch apps yet: use a schedule that checks the app, or a webhook.".to_owned(),
            )),
            Self::Unavailable(_) => Err(Failure::Status(
                409,
                "Connected apps are not set up here, so app events are unavailable.".to_owned(),
            )),
            Self::Fails(message) => Err(Failure::Status(400, message.clone())),
        }
    }

    /// `unavailableText(reason)` of the host.
    fn unavailable_text(&self) -> Result<&'static str, Failure> {
        match self {
            Self::Unavailable("self-hosted") => Ok(
                "App events need OpenMausBot's connected apps. This server uses its own Composio key, so a bot cannot watch apps here yet: use a schedule that checks the app, or a webhook.",
            ),
            Self::Unavailable(_) => {
                Ok("Connected apps are not set up here, so a bot cannot watch apps yet.")
            }
            Self::Managed => Err(Failure::NotPorted(
                "the app events catalog, which the connected-apps service gives".to_owned(),
            )),
            Self::Fails(message) => Err(Failure::Status(400, message.clone())),
        }
    }
}

/// What a route answers when the manager does not go on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    Status(u16, String),
    NotPorted(String),
}

/// `label(slug)` of `server/app-event-catalog.ts:16-17`.
pub fn app_label(slug: &str) -> String {
    match slug {
        "googlecalendar" => return "Google Calendar".to_owned(),
        "googlesheets" => return "Google Sheets".to_owned(),
        "github" => return "GitHub".to_owned(),
        "hubspot" => return "HubSpot".to_owned(),
        _ => {}
    }
    slug.split(['-', '_'])
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                // `part[0].toUpperCase()`: one UTF-16 unit, so a character outside the BMP stays.
                Some(first) if (first as u32) < 0x10000 => {
                    first.to_uppercase().collect::<String>() + chars.as_str()
                }
                _ => part.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `Object.hasOwn(value, key)`: `Err` where it throws (on `null`).
fn has_own(value: &Value, key: &str) -> Result<bool, String> {
    match value {
        Value::Null => Err("Cannot convert undefined or null to object".to_owned()),
        Value::Object(map) => Ok(map.contains_key(key)),
        Value::Array(items) => Ok(key == "length"
            || key
                .parse::<usize>()
                .is_ok_and(|index| index < items.len() && index.to_string() == key)),
        Value::String(text) => Ok(key == "length"
            || key
                .parse::<usize>()
                .is_ok_and(|index| index < js::utf16_len(text) && index.to_string() == key)),
        Value::Bool(_) | Value::Number(_) => Ok(false),
    }
}

/// `botMayWatchApp(bot, app)` (`packages/phone-protocol/src/app-triggers.ts:179-187`).
pub fn bot_may_watch_app(bot: &Obj, app: &str) -> Result<bool, String> {
    if bot.get("composio") == Some(&Value::Bool(false)) {
        return Ok(false);
    }
    if let Some(tools) = bot.get("connectorTools").filter(|v| !js::is_undefined(v))
        && !has_own(tools, app)?
    {
        return Ok(false);
    }
    if let Some(scopes) = bot.get("connectorScopes").filter(|v| !js::is_undefined(v)) {
        let apps = match scopes {
            Value::Null => {
                return Err("Cannot read properties of null (reading 'apps')".to_owned());
            }
            Value::Object(map) => map.get("apps").cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        };
        if !has_own(&apps, app)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub struct AppTriggers {
    file: PathBuf,
    service: Service,
    triggers: Vec<Obj>,
    attempts: Vec<Obj>,
    deleted: Vec<Obj>,
    poller_id: String,
    cursor: Value,
    unreadable: bool,
}

/// `filterSchema`: a strict object of up to four trimmed strings. The output keeps the schema's order.
fn filter(value: Option<&Value>) -> Option<Value> {
    let map = value?.as_object()?;
    const FIELDS: [&str; 4] = ["from", "subject", "label", "text"];
    if map.keys().any(|key| !FIELDS.contains(&key.as_str())) {
        return None;
    }
    let mut out = Obj::new();
    for key in FIELDS {
        if let Some(value) = map.get(key) {
            let trimmed = js::trim(string(Some(value)).ok()?).to_owned();
            if js::utf16_len(&trimmed) > APP_FILTER_MAX {
                return None;
            }
            out.insert(key.to_owned(), Value::String(trimmed));
        }
    }
    Some(Value::Object(out))
}

fn plain_number(value: Option<&Value>) -> Option<Value> {
    number(value).ok().map(crate::js_text::number_value)
}

fn counter(value: Option<&Value>) -> Option<Value> {
    int(value, Some(0.0), None)
        .ok()
        .map(crate::js_text::number_value)
}

/// `z.record(z.string(), inner)`: own keys in JavaScript's order, `__proto__` left out.
fn record(value: Option<&Value>, inner: impl Fn(&Value) -> Option<Value>) -> Option<Value> {
    let map = value?.as_object()?;
    let mut out = Obj::new();
    for key in auth_rs::js::object_keys(map) {
        if key == "__proto__" {
            continue;
        }
        out.insert(key.to_owned(), inner(&map[key])?);
    }
    Some(Value::Object(out))
}

fn remote(value: Option<&Value>) -> Option<Value> {
    let mut read = Reader::new(value?)?;
    read.maybe("triggerId", text)?;
    read.take("state", options(&["active", "pending", "error"]))?;
    read.maybe("error", text)?;
    read.maybe("syncedAt", plain_number)?;
    Some(read.done())
}

fn problem(value: Option<&Value>) -> Option<Value> {
    let value = value?;
    let kind = value.get("kind").and_then(Value::as_str);
    let mut read = Reader::new(value)?;
    match kind {
        Some("reconnect") => {
            read.take("kind", text)?;
            read.take("at", plain_number)?;
        }
        Some("error") => {
            read.take("kind", text)?;
            read.take("text", text)?;
            read.take("at", plain_number)?;
        }
        _ => return None,
    }
    Some(read.done())
}

fn skipped(value: Option<&Value>) -> Option<Value> {
    let mut read = Reader::new(value?)?;
    read.take("day", text)?;
    for key in ["dailyLimit", "queueFull", "expired", "tooMany"] {
        read.take(key, plain_number)?;
    }
    Some(read.done())
}

fn drops(value: Option<&Value>) -> Option<Value> {
    let counts = |value: Option<&Value>| record(value, |item| plain_number(Some(item)));
    let mut read = Reader::new(value?)?;
    read.take("day", text)?;
    read.take("base", counts)?;
    read.take("last", counts)?;
    Some(read.done())
}

/// `storedSchema` (`server/app-triggers.ts:82-114`).
fn stored_trigger(value: &Value) -> Option<Value> {
    let mut read = Reader::new(value)?;
    read.take("id", text_min1)?;
    read.take("name", text)?;
    read.take("prompt", text)?;
    read.take("botId", text_min1)?;
    read.take("runOn", options(&["maus", "cloud"]))?;
    read.take("enabled", flag)?;
    read.take("app", text_min1)?;
    read.take("appName", text)?;
    read.take("event", text_min1)?;
    read.take("eventName", text)?;
    read.take("delivery", options(&["instant", "poll"]))?;
    read.take("accountId", text_min1)?;
    read.maybe("accountLabel", text)?;
    read.take("config", |value| {
        record(value, |item| Some(js_ordered(item)))
    })?;
    read.caught("filter", filter);
    read.take("remote", remote)?;
    read.caught("problem", problem);
    read.maybe("sourceThreadId", text)?;
    read.caught("sameConversation", flag);
    read.take("received", counter)?;
    read.take("filtered", counter)?;
    read.caught("skipped", skipped);
    read.maybe("lastEventAt", plain_number)?;
    read.maybe("lastRunId", text)?;
    read.take("createdAt", plain_number)?;
    read.take("updatedAt", plain_number)?;
    read.caught("drops", drops);
    Some(read.done())
}

/// `attemptSchema`.
fn attempt(value: &Value) -> Option<Value> {
    let mut read = Reader::new(value)?;
    read.take("id", text)?;
    read.take("triggerId", text)?;
    read.take("eventId", text)?;
    read.take("at", plain_number)?;
    read.take(
        "outcome",
        options(&[
            "started",
            "joined",
            "filtered",
            "duplicate",
            "skipped",
            "rejected",
        ]),
    )?;
    read.maybe("reason", text)?;
    read.maybe("runId", text)?;
    read.maybe("preview", text)?;
    Some(read.done())
}

fn deleted_entry(value: &Value) -> Option<Value> {
    let mut read = Reader::new(value)?;
    read.take("at", plain_number)?;
    read.take("trigger", |value| value.and_then(stored_trigger))?;
    Some(read.done())
}

struct File {
    poller_id: String,
    cursor: Value,
    triggers: Vec<Obj>,
    attempts: Vec<Obj>,
    deleted: Vec<Obj>,
}

/// `fileSchema` (`server/app-triggers.ts:126-133`).
fn read_file(value: &Value) -> Option<File> {
    let file = value.as_object()?;
    if number(file.get("version")).ok()? != 1.0 {
        return None;
    }
    let poller_id = string(file.get("pollerId")).ok()?;
    if !(8..=64).contains(&poller_id.len())
        || !poller_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let cursor = counter(file.get("cursor"))?;
    let objects = |values: Vec<Value>| values.into_iter().map(js::obj).collect::<Vec<_>>();
    let triggers = objects(list(file.get("triggers"), stored_trigger)?);
    let attempts = match file.get("attempts") {
        None => Vec::new(),
        some => objects(list(some, attempt)?),
    };
    let deleted = match file.get("deleted") {
        None => Vec::new(),
        some => objects(list(some, deleted_entry)?),
    };
    Some(File {
        poller_id: poller_id.to_owned(),
        cursor,
        triggers,
        attempts,
        deleted,
    })
}

/// What a route needs of the server around it.
pub trait Host {
    fn now(&self) -> i64;
    fn emit(&mut self, frame: Value);
    /// Whether the place keeps routine runs (`routines.json`), whose queue is not ported.
    fn routine_runs_kept(&self) -> bool;
}

/// `AppTriggerPatch` as the PATCH route builds it.
#[derive(Debug, Clone, Default)]
pub struct Patch {
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub run_on: Option<String>,
    /// `Some(None)`: `filter: null`.
    pub filter: Option<Option<Value>>,
    pub config: Option<Value>,
    pub enabled: Option<bool>,
    pub same_conversation: Option<bool>,
}

impl Patch {
    /// The route's patch from a request body (`server/app-trigger-host.ts:148-157`).
    pub fn from_body(body: &Value) -> Result<Self, String> {
        let field = |key: &str| -> Result<Option<&Value>, String> {
            match body {
                Value::Null => Err(format!("Cannot read properties of null (reading '{key}')")),
                Value::Object(map) => Ok(map.get(key)),
                _ => Ok(None),
            }
        };
        let text = |key: &str| -> Result<Option<String>, String> {
            Ok(field(key)?.and_then(Value::as_str).map(str::to_owned))
        };
        let name = text("name")?;
        let prompt = text("prompt")?;
        let run_on = text("runOn")?.filter(|run_on| run_on == "maus" || run_on == "cloud");
        let filter = match field("filter")? {
            Some(Value::Null) => Some(None),
            Some(value @ (Value::Object(_) | Value::Array(_))) => Some(Some(value.clone())),
            _ => None,
        };
        let config = match field("config")? {
            Some(value @ (Value::Object(_) | Value::Array(_))) => Some(value.clone()),
            _ => None,
        };
        let enabled = field("enabled")?.and_then(Value::as_bool);
        let same_conversation = field("sameConversation")?.and_then(Value::as_bool);
        Ok(Self {
            name,
            prompt,
            run_on,
            filter,
            config,
            enabled,
            same_conversation,
        })
    }
}

/// `cleanFilter(filter)`.
fn clean_filter(given: Option<&Value>) -> Result<Option<Value>, Failure> {
    let Some(given) = given else {
        return Ok(None);
    };
    let Some(Value::Object(parsed)) = filter(Some(given)) else {
        return Err(Failure::Status(
            400,
            format!(
                "The filter takes from, subject, label and text, each at most {APP_FILTER_MAX} characters."
            ),
        ));
    };
    let kept: Obj = parsed
        .into_iter()
        .filter(|(_, value)| value.as_str().is_some_and(|text| !text.is_empty()))
        .collect();
    Ok((!kept.is_empty()).then_some(Value::Object(kept)))
}

impl AppTriggers {
    /// Reads `<data_dir>/app-triggers.json` as the constructor does (`server/app-triggers.ts:218-236`).
    pub fn open(data_dir: &Path, service: Service, now: i64) -> Self {
        let file = data_dir.join(APP_TRIGGERS_FILE);
        let poller_id = crate::webhooks::seal::random_bytes::<16>()
            .map(|bytes| crate::webhooks::seal::base64url(&bytes))
            .unwrap_or_else(|_| uuid::Uuid::new_v4().simple().to_string());
        let mut manager = Self {
            file,
            service,
            triggers: Vec::new(),
            attempts: Vec::new(),
            deleted: Vec::new(),
            poller_id,
            cursor: Value::from(0),
            unreadable: false,
        };
        let read = match std::fs::read(&manager.file) {
            Ok(bytes) => crate::js_text::json_parse(&String::from_utf8_lossy(&bytes))
                .as_ref()
                .and_then(read_file),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return manager,
            Err(_) => None,
        };
        match read {
            Some(file) => {
                manager.poller_id = file.poller_id;
                manager.cursor = file.cursor;
                manager.triggers = file.triggers;
                let mut attempts = file.attempts;
                if attempts.len() > MAX_ATTEMPTS {
                    attempts.drain(..attempts.len() - MAX_ATTEMPTS);
                }
                manager.attempts = attempts;
                manager.deleted = file
                    .deleted
                    .into_iter()
                    .filter(|entry| entry_at(entry) >= (now - RESTORE_WINDOW_MS) as f64)
                    .collect();
            }
            None => {
                manager.unreadable = true;
                eprintln!(
                    "app triggers: ignoring unreadable {}: the file does not hold saved app automations",
                    manager.file.display()
                );
            }
        }
        manager
    }

    pub fn service(&self) -> &Service {
        &self.service
    }

    /// `list()`: without the drop counts.
    pub fn list(&self) -> Vec<Obj> {
        self.triggers
            .iter()
            .map(|trigger| js::without(trigger, &["drops"]))
            .collect()
    }

    /// `snapshot()`: `{ triggers, attempts, service }`.
    pub fn snapshot(&self) -> Result<Obj, Failure> {
        let service = self.service.json()?;
        let mut snapshot = Obj::new();
        snapshot.insert(
            "triggers".into(),
            Value::Array(self.list().into_iter().map(Value::Object).collect()),
        );
        snapshot.insert(
            "attempts".into(),
            Value::Array(self.attempts.iter().cloned().map(Value::Object).collect()),
        );
        snapshot.insert("service".into(), service);
        Ok(snapshot)
    }

    /// `catalog(bot)` of the host for `GET /api/app-triggers/events`.
    pub fn catalog(&self) -> Result<Value, Failure> {
        let text = self.service.unavailable_text()?;
        Ok(json!({ "apps": [], "notConnected": [], "unavailable": text }))
    }

    /// `reconcile()`: nothing to do while the service is not available.
    pub fn reconcile(&self) -> Result<(), Failure> {
        match &self.service {
            Service::Unavailable(_) => Ok(()),
            Service::Managed => Err(Failure::NotPorted(
                "reconciling app automations with the connected-apps service".to_owned(),
            )),
            Service::Fails(message) => Err(Failure::Status(400, message.clone())),
        }
    }

    fn assert_writable(&self) -> Result<(), Failure> {
        if self.unreadable {
            return Err(Failure::Status(503, UNREADABLE.to_owned()));
        }
        Ok(())
    }

    /// `create(input)` while the service is not there: it goes no further than its checks.
    pub fn create(&self) -> Result<Obj, Failure> {
        self.assert_writable()?;
        self.service.assert_available()?;
        Err(Failure::NotPorted(
            "making an app automation on the connected-apps service".to_owned(),
        ))
    }

    fn find(&self, id: &str) -> Option<usize> {
        self.triggers
            .iter()
            .position(|trigger| get_str(trigger, "id") == Some(id))
    }

    /// `runNow(id)`: none when there is no such automation.
    pub fn run_now(&self, id: &str) -> Result<Option<Value>, Failure> {
        let Some(at) = self.find(id) else {
            return Ok(None);
        };
        let remote = get(&self.triggers[at], "remote").and_then(Value::as_object);
        let bound = remote.is_some_and(|remote| {
            get_str(remote, "triggerId").is_some_and(|id| !id.is_empty())
                && get_str(remote, "state") == Some("active")
        });
        if bound && let Service::Fails(message) = &self.service {
            return Err(Failure::Status(400, message.clone()));
        }
        Err(Failure::NotPorted(
            "a test run of an app automation (the routine queue)".to_owned(),
        ))
    }

    /// `markRemoteFailure` for a call the service could not take: still pending, with why.
    fn mark_pending(trigger: &mut Obj, message: &str) {
        let mut remote = get(trigger, "remote")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        remote.insert("state".into(), Value::String("pending".to_owned()));
        remote.insert("error".into(), Value::String(message.to_owned()));
        trigger.insert("remote".into(), Value::Object(remote));
    }

    /// The call `applyEnabled` would make, as it ends when the service is not reachable.
    fn apply_enabled(&self, trigger_id: Option<&str>) -> Result<(), String> {
        let Some(_) = trigger_id.filter(|id| !id.is_empty()) else {
            return Ok(());
        };
        if self.service.out_of_reach()? {
            return Ok(());
        }
        Err(NO_ACCESS.to_owned())
    }

    /// `update(id, patch)`: none when there is no such automation.
    pub fn update(
        &mut self,
        id: &str,
        patch: Patch,
        host: &mut dyn Host,
    ) -> Result<Option<Obj>, Failure> {
        self.assert_writable()?;
        let Some(at) = self.find(id) else {
            return Ok(None);
        };
        if matches!(self.service, Service::Managed) {
            return Err(Failure::NotPorted(
                "a change to an app automation while the connected-apps service is there"
                    .to_owned(),
            ));
        }
        let trigger = &self.triggers[at];
        let name = match &patch.name {
            None => get_str(trigger, "name").unwrap_or("").to_owned(),
            Some(name) => js::slice_utf16(js::trim(name), 0, NAME_MAX),
        };
        if name.is_empty() {
            return Err(Failure::Status(
                400,
                "An automation needs a name.".to_owned(),
            ));
        }
        if patch
            .prompt
            .as_deref()
            .is_some_and(|prompt| js::utf16_len(js::trim(prompt)) > PROMPT_MAX)
        {
            return Err(Failure::Status(
                400,
                format!("Instructions can be at most {PROMPT_MAX} characters."),
            ));
        }
        let filter = match &patch.filter {
            None => get(trigger, "filter").cloned(),
            Some(given) => clean_filter(given.as_ref())?,
        };
        if patch.filter.is_some() || patch.config.is_some() {
            self.service.assert_available()?;
        }
        if patch.enabled == Some(false) && host.routine_runs_kept() {
            return Err(Failure::NotPorted(
                "cancelling a paused app automation's queued runs (the routine queue)".to_owned(),
            ));
        }
        let now = host.now();
        let remote_id = get(&self.triggers[at], "remote")
            .and_then(Value::as_object)
            .and_then(|remote| get_str(remote, "triggerId"))
            .map(str::to_owned);
        let mut trigger = self.triggers[at].clone();
        let prompt = match &patch.prompt {
            None => get(&trigger, "prompt").cloned().unwrap_or(Value::Null),
            Some(prompt) => Value::String(js::trim(prompt).to_owned()),
        };
        let run_on = patch
            .run_on
            .clone()
            .map(Value::String)
            .or_else(|| get(&trigger, "runOn").cloned())
            .unwrap_or(Value::Null);
        let enabled = patch
            .enabled
            .map(Value::Bool)
            .or_else(|| get(&trigger, "enabled").cloned())
            .unwrap_or(Value::Null);
        let config = get(&trigger, "config")
            .cloned()
            .unwrap_or_else(|| json!({}));
        trigger.insert("name".into(), Value::String(name));
        trigger.insert("prompt".into(), prompt);
        trigger.insert("runOn".into(), run_on);
        trigger.insert("enabled".into(), enabled);
        trigger.insert("config".into(), config);
        trigger.insert("updatedAt".into(), Value::from(now));
        match filter {
            Some(filter) => {
                trigger.insert("filter".into(), filter);
            }
            None => js::delete(&mut trigger, "filter"),
        }
        match patch.same_conversation {
            Some(true) => {
                trigger.insert("sameConversation".into(), Value::Bool(true));
            }
            Some(false) => js::delete(&mut trigger, "sameConversation"),
            None => {}
        }
        self.triggers[at] = trigger;
        if let Err(message) = self.apply_enabled(remote_id.as_deref()) {
            Self::mark_pending(&mut self.triggers[at], &message);
        }
        self.save()?;
        let public = js::without(&self.triggers[at], &["drops"]);
        let bot_id = get_str(&public, "botId").unwrap_or("").to_owned();
        host.emit(json!({ "kind": "app-trigger", "botId": bot_id, "trigger": Value::Object(public.clone()) }));
        Ok(Some(public))
    }

    /// Whether any automation belongs to `bot_id`.
    pub fn holds_bot(&self, bot_id: &str) -> bool {
        self.triggers
            .iter()
            .any(|trigger| get_str(trigger, "botId") == Some(bot_id))
    }

    /// The bots the automations belong to.
    pub fn bot_ids(&self) -> Vec<String> {
        self.triggers
            .iter()
            .filter_map(|trigger| get_str(trigger, "botId").map(str::to_owned))
            .collect()
    }

    /// `remove(id)`.
    pub fn remove(&mut self, id: &str, host: &mut dyn Host) -> Result<bool, Failure> {
        self.assert_writable()?;
        if self.find(id).is_some() && host.routine_runs_kept() {
            return Err(Failure::NotPorted(
                "cancelling a deleted app automation's queued runs (the routine queue)".to_owned(),
            ));
        }
        self.remove_kept_runs(id, host)
    }

    /// What `removeFor(botId)` does with a deleted bot's automations (`server/bot-automations.ts:26-28`):
    /// each is removed; one that cannot be is left, as the original logs and leaves it.
    pub fn remove_for_bot(&mut self, bot_id: &str, host: &mut dyn Host) {
        let ids: Vec<String> = self
            .triggers
            .iter()
            .filter(|trigger| get_str(trigger, "botId") == Some(bot_id))
            .filter_map(|trigger| get_str(trigger, "id").map(str::to_owned))
            .collect();
        for id in ids {
            if let Err(error) = self.remove_kept_runs(&id, host) {
                eprintln!(
                    "automations: could not remove deleted bot {bot_id}'s app event yet: {error:?}"
                );
            }
        }
    }

    /// `remove(id)`, leaving queued runs to the routine queue.
    fn remove_kept_runs(&mut self, id: &str, host: &mut dyn Host) -> Result<bool, Failure> {
        self.assert_writable()?;
        let Some(at) = self.find(id) else {
            return Ok(false);
        };
        if matches!(self.service, Service::Managed) {
            return Err(Failure::NotPorted(
                "removing an app automation's copy on the connected-apps service".to_owned(),
            ));
        }
        let now = host.now();
        let trigger = self.triggers.remove(at);
        let mut deleted: Vec<Obj> = std::mem::take(&mut self.deleted)
            .into_iter()
            .filter(|entry| {
                entry_at(entry) >= (now - RESTORE_WINDOW_MS) as f64
                    && get(entry, "trigger")
                        .and_then(Value::as_object)
                        .and_then(|trigger| get_str(trigger, "id"))
                        != Some(id)
            })
            .collect();
        let mut entry = Obj::new();
        entry.insert("at".into(), Value::from(now));
        entry.insert("trigger".into(), Value::Object(trigger));
        deleted.push(entry);
        if deleted.len() > MAX_DELETED {
            deleted.drain(..deleted.len() - MAX_DELETED);
        }
        self.deleted = deleted;
        self.save()?;
        // `release(triggerId)`: a call that cannot be made leaves it for reconciliation, in memory.
        host.emit(json!({ "kind": "app-trigger.deleted", "triggerId": id }));
        Ok(true)
    }

    /// The automations a deleted bot leaves: the original keeps them, paused by reconciliation
    /// when the service is there; nothing is done here either.
    pub fn save(&self) -> Result<(), Failure> {
        if self.unreadable {
            return Ok(());
        }
        let list = |items: &[Obj]| Value::Array(items.iter().cloned().map(Value::Object).collect());
        let file = json!({
            "version": 1,
            "pollerId": self.poller_id,
            "cursor": self.cursor,
            "triggers": list(&self.triggers),
            "attempts": list(&self.attempts),
            "deleted": list(&self.deleted),
        });
        let dir = self.file.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(dir).map_err(|error| Failure::Status(500, error.to_string()))?;
        crate::store::write_atomic(&self.file, &js::stringify_pretty(&js_ordered(&file)))
            .map_err(|error| Failure::Status(500, error))
    }
}

fn entry_at(entry: &Obj) -> f64 {
    get(entry, "at").and_then(Value::as_f64).unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_as_the_catalog_writes_them() {
        assert_eq!(app_label("github"), "GitHub");
        assert_eq!(app_label("google_drive-x"), "Google Drive X");
        assert_eq!(app_label(""), "");
        assert_eq!(app_label("a__b"), "A  B");
    }

    #[test]
    fn service_from_config_and_environment() {
        let env = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        assert_eq!(
            Service::from_config(None, &env(&[])),
            Service::Unavailable("unavailable")
        );
        assert_eq!(
            Service::from_config(Some(" k "), &env(&[])),
            Service::Unavailable("self-hosted")
        );
        assert_eq!(
            Service::from_config(Some("k"), &env(&[("COMPOSIO_API_KEY", "")])),
            Service::from_config(None, &env(&[])),
        );
        assert_eq!(
            Service::from_config(None, &env(&[("OMB_COMPOSIO_BROKER", " OFF ")])),
            Service::Unavailable("off")
        );
        assert_eq!(
            Service::from_config(
                None,
                &env(&[
                    ("OMB_COMPOSIO_BROKER_URL", "https://x"),
                    ("OMB_COMPOSIO_BROKER_TOKEN", "abc")
                ])
            ),
            Service::Fails("The connected-apps service token is invalid".to_owned())
        );
    }

    #[test]
    fn a_bot_watches_only_granted_apps() {
        let bot = |value: Value| js::obj(value);
        assert_eq!(bot_may_watch_app(&bot(json!({})), "gmail"), Ok(true));
        assert_eq!(
            bot_may_watch_app(&bot(json!({ "composio": false })), "gmail"),
            Ok(false)
        );
        assert_eq!(
            bot_may_watch_app(&bot(json!({ "connectorTools": { "gmail": {} } })), "gmail"),
            Ok(true)
        );
        assert_eq!(
            bot_may_watch_app(&bot(json!({ "connectorScopes": { "apps": {} } })), "gmail"),
            Ok(false)
        );
    }
}
