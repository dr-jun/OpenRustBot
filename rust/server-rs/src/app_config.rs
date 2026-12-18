//! App settings (`GET/PUT/PATCH /api/config`, `GET/PUT /api/time-zone`, `PUT /api/window-prefs`,
//! `server/routes/config.ts`, `server/config.ts`, `server/routes/app-settings.ts`,
//! `server/routes/time-zone.ts`, feature F05).
//!
//! Reuses K007's `usage_caps_config::parse_usage_caps`, F28's `voice` and `live` settings helpers,
//! and `workspace_banner` summary/record. External-network key verification, Electron browser
//! profile partition erasure, container runtime per-bot VM counting, and F15 backup-model
//! availability checks stop cleanly at `NotPorted`.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::js::{Obj, trim, utf16_len};
use crate::usage_caps_config::parse_usage_caps;
use crate::voice::{VoicePlace, get_str, parse_live, read_config_file};
use crate::workspace_banner::{StoredBanner, banner_summary};

pub const WINDOW_PREFS_BAD_VALUES: &str = "values must be an object of preference id to value";
pub const WINDOW_PREFS_OWNER_ONLY: &str = "Only the owner's window reports its preferences.";
pub const TIME_ZONE_COMPUTER_OWN: &str = "This computer tells time in its own time zone.";

const HINT_MIN_LENGTH: usize = 12;
const DEFAULT_ROOM_TURN_TIMEOUT_MINUTES: i64 = 5;
const DEFAULT_MCP_CALL_TIMEOUT_MINUTES: i64 = 10;
const DEFAULT_CACHE_KEEPWARM_WINDOW_MINUTES: i64 = 180;
const MAX_CACHE_KEEPWARM_WINDOW_MINUTES: i64 = 1_440;
const DEFAULT_SKILL_REVIEW_STEPS: i64 = 10;
const MIN_SKILL_REVIEW_STEPS: i64 = 3;
const MAX_SKILL_REVIEW_STEPS: i64 = 100;
const DEFAULT_DECISION_RETENTION_DAYS: i64 = 180;
const MAX_DECISION_RETENTION_DAYS: i64 = 3_650;
const MAX_CONCURRENT_BOT_THREADS: i64 = 16;
const DEFAULT_THREADS_FLOOR: i64 = 3;
const MIN_THREAD_EVENT_LOG_BYTES: i64 = 256 * 1024;
const MAX_THREAD_EVENT_LOG_BYTES: i64 = 4 * 1024 * 1024 * 1024;
const DEFAULT_LOCAL_VM_MAX_INSTANCES: i64 = 2;
const DEFAULT_LOCAL_VM_IDLE_TIMEOUT_MINUTES: i64 = 480;
const OPENCODE_PROVIDER_KEY_LIMIT: usize = 20;
const OPENROUTER_DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";
const OPENROUTER_DEFAULT_MODEL: &str = "google/gemini-2.5-flash-lite";
const IMAGE_MAX_PER_TURN_DEFAULT: i64 = 4;

const EFFORT_LEVELS: &[&str] = &["minimal", "low", "medium", "high", "max"];
const IMAGE_PROVIDERS: &[&str] = &[
    "openai",
    "xai",
    "gemini",
    "openrouter",
    "higgsfield",
    "custom",
];
const IMAGE_COMPLEXITIES: &[&str] = &["fast", "balanced", "high"];
const SKIN_IDS: &[&str] = &[
    "midnight",
    "atelier",
    "foundry",
    "lagoon",
    "graphite",
    "linen",
    "dusk",
    "daylight",
    "meadow",
    "pop",
    "halloween",
    "diwali",
    "aurora",
    "system",
];
const FONT_IDS: &[&str] = &["skin", "system", "inter", "poppins", "serif"];
const CHAT_WIDTH_IDS: &[&str] = &["standard", "wide", "full"];
const SEND_KEYS: &[&str] = &["enter", "shift-enter", "mod-enter"];
const PLACE_SWATCHES: &[&str] = &["blue", "green", "amber", "rose", "violet", "slate", "none"];
const TALK_KEYS: &[&str] = &["ctrl-opt-space", "ctrl-shift-space", "opt-shift-space"];

const WORKSPACE_CREDENTIAL_ENV: &[&str] = &[
    "XAI_API_KEY",
    "MISTRAL_API_KEY",
    "CEREBRAS_API_KEY",
    "OMB_GROQ_API_KEY",
    "OMB_GREENFERENCE_API_KEY",
    "OMB_MODELGO_API_KEY",
    "OMB_META_API_KEY",
    "OMB_DEEPSEEK_API_KEY",
    "OMB_ANTHROPIC_API_KEY",
    "OMB_ANTHROPIC_API_URL",
    "OMB_HOSTED_MODEL_TOKEN",
    "OMB_HOSTED_MODELS",
    "OPENAI_COMPAT_API_KEY",
    "OPENAI_COMPAT_URL",
    "OMB_OPENAI_API_KEY",
    "OMB_OPENROUTER_API_KEY",
    "BOX_TOKEN",
    "OPENCODE_API_KEY",
    "OMB_TTS_KEY",
    "OMB_FISH_AUDIO_API_KEY",
    "OMB_GEMINI_API_KEY",
    "OMB_JEV_API_KEY",
    "OMB_OPENROUTER_DECIDER_KEY",
    "OMB_WORKERS_AI_TOKEN",
    "OMB_CUSTOM_DECIDER_KEY",
    "OMB_OPENAI_IMAGE_KEY",
    "OMB_CUSTOM_IMAGE_KEY",
    "OMB_GEMINI_IMAGE_KEY",
    "OMB_OPENAI_LIVE_KEY",
    "OMB_TREG_KEY",
    "OMB_POSTIZ_API_KEY",
    "COMPOSIO_API_KEY",
    "OMB_COMPOSIO_BROKER_TOKEN",
    "OMB_CLOUD_BOAT_TOKEN",
    "OMB_CLOUD_VOICE_TOKEN",
    "OMB_CLOUD_DECIDER_TOKEN",
    "OMB_CLOUD_AI_TOKEN",
    "OMB_CLOUD_X_TOKEN",
    "OMB_CLOUD_HOSTING_TOKEN",
    "OMB_CLOUD_CONNECTED_APPS_GRANT",
    "OMB_BROWSER_CONNECTION",
    "OMB_USER_DATA",
    "OMB_BOAT_API",
];

const PROVIDER_CREDENTIAL_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "DEEPSEEK_API_KEY",
    "GROQ_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "TOGETHER_API_KEY",
    "FIREWORKS_API_KEY",
    "PERPLEXITY_API_KEY",
    "COHERE_API_KEY",
    "VENICE_API_KEY",
];

const OPENCODE_PROVIDER_ENV: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "DEEPSEEK_API_KEY",
    "GROQ_API_KEY",
    "TOGETHER_API_KEY",
    "FIREWORKS_API_KEY",
    "PERPLEXITY_API_KEY",
    "COHERE_API_KEY",
    "VENICE_API_KEY",
];

/// In-memory window preferences reported by the owner's window (`PUT /api/window-prefs`).
#[derive(Debug, Default)]
pub struct WindowPrefs {
    values: HashMap<String, Value>,
}

impl WindowPrefs {
    pub fn report(&mut self, body: &Value) -> Result<(), &'static str> {
        let Some(obj) = body.as_object() else {
            return Err(WINDOW_PREFS_BAD_VALUES);
        };
        if obj.len() != 1 || !obj.contains_key("values") {
            return Err(WINDOW_PREFS_BAD_VALUES);
        }
        let Some(values) = obj.get("values").and_then(Value::as_object) else {
            return Err(WINDOW_PREFS_BAD_VALUES);
        };
        for (id, value) in values {
            if let Some(normalized) = validate_window_pref(id, value) {
                self.values.insert(id.clone(), normalized);
            }
        }
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&Value> {
        self.values.get(id)
    }
}

fn validate_window_pref(id: &str, value: &Value) -> Option<Value> {
    match id {
        "appearance.skin" => value
            .as_str()
            .filter(|s| SKIN_IDS.contains(s))
            .map(Value::from),
        "appearance.font" => value
            .as_str()
            .filter(|s| FONT_IDS.contains(s))
            .map(Value::from),
        "appearance.chatWidth" => value
            .as_str()
            .filter(|s| CHAT_WIDTH_IDS.contains(s))
            .map(Value::from),
        "general.sendKey" => value
            .as_str()
            .filter(|s| SEND_KEYS.contains(s))
            .map(Value::from),
        "appearance.toolsLayout" => value
            .as_str()
            .filter(|s| matches!(*s, "rows" | "toolbar"))
            .map(Value::from),
        "appearance.sidebarColor" => value
            .as_str()
            .filter(|s| PLACE_SWATCHES.contains(s))
            .map(Value::from),
        "general.followUp" => value
            .as_str()
            .filter(|s| matches!(*s, "steer" | "queue"))
            .map(Value::from),
        "appearance.advanced"
        | "general.notificationSounds"
        | "appearance.userBubbles"
        | "appearance.runCard"
        | "appearance.showThreads"
        | "appearance.pinnedCircles"
        | "appearance.universalPins"
        | "appearance.showComputers"
        | "appearance.windowFrame"
        | "general.finishedNotifications"
        | "general.notificationFeed"
        | "general.analytics"
        | "general.openAtLogin"
        | "account.productEmails"
        | "remote.wifi"
        | "remote.relay"
        | "remote.tailscale"
        | "remote.keepAwake" => value.as_bool().map(Value::Bool),
        "appearance.pinnedPages" => {
            let items = value.as_array()?;
            if items.len() > 6 {
                return None;
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let map = item.as_object()?;
                if map.len() != 2 || !map.contains_key("name") || !map.contains_key("url") {
                    return None;
                }
                let name = trim(map.get("name")?.as_str()?);
                let url = trim(map.get("url")?.as_str()?);
                let name_len = utf16_len(name);
                let url_len = utf16_len(url);
                if !(1..=40).contains(&name_len) || url_len > 2048 {
                    return None;
                }
                let starts_http = url.starts_with("http://") || url.starts_with("https://");
                let has_ws = url.chars().any(char::is_whitespace);
                let after_scheme = url
                    .strip_prefix("https://")
                    .or_else(|| url.strip_prefix("http://"))
                    .unwrap_or_default();
                if !starts_http || has_ws || after_scheme.is_empty() {
                    return None;
                }
                out.push(json!({ "name": name, "url": url }));
            }
            Some(Value::Array(out))
        }
        "general.talkShortcut" => {
            let map = value.as_object()?;
            if map.len() != 2 || !map.contains_key("enabled") || !map.contains_key("key") {
                return None;
            }
            let enabled = map.get("enabled")?.as_bool()?;
            let key = map.get("key")?.as_str().filter(|s| TALK_KEYS.contains(s))?;
            Some(json!({ "enabled": enabled, "key": key }))
        }
        _ => None,
    }
}

/// `knownTimeZone(value)` (`server/time-zone.ts:15-23`).
pub fn known_time_zone(value: Option<&str>) -> Option<String> {
    let raw = value?;
    if raw.len() > 64 {
        return None;
    }
    if raw != "UTC" {
        let mut parts = raw.split('/');
        let first = parts.next()?;
        let rest: Vec<&str> = parts.collect();
        if !(1..=2).contains(&rest.len()) {
            return None;
        }
        let first_ok = first
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
            && first
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'));
        let rest_ok = rest.iter().all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'))
        });
        if !first_ok || !rest_ok {
            return None;
        }
    }
    jiff::tz::TimeZone::get(raw).ok()?;
    Some(raw.to_owned())
}

/// `currentTimeZone(env)` (`server/time-zone.ts:26-28`).
pub fn current_time_zone(env: &HashMap<String, String>) -> String {
    if let Some(tz) = known_time_zone(env.get("TZ").map(String::as_str)) {
        return tz;
    }
    jiff::tz::TimeZone::system()
        .iana_name()
        .unwrap_or("UTC")
        .to_owned()
}

/// Server-held config environment mirror (`syncCredentialEnv` updates it alongside `config.json`).
#[derive(Debug, Clone)]
pub struct AppConfigState {
    data_dir: PathBuf,
    env: HashMap<String, String>,
    desktop_managed: bool,
}

impl AppConfigState {
    pub fn new(data_dir: PathBuf, env: HashMap<String, String>, desktop_managed: bool) -> Self {
        Self {
            data_dir,
            env,
            desktop_managed,
        }
    }

    pub fn env(&self) -> &HashMap<String, String> {
        &self.env
    }

    fn env_val(&self, name: &str) -> Option<&str> {
        self.env.get(name).map(String::as_str)
    }

    fn set_env(&mut self, name: &str, value: Option<&str>) {
        match value {
            Some(v) if !v.is_empty() => {
                self.env.insert(name.to_owned(), v.to_owned());
            }
            _ => {
                self.env.remove(name);
            }
        }
    }

    /// `loadConfig()` (`server/config.ts:699-758`): reads `config.json` and overlays credential env vars.
    pub fn load_effective_config(&self, voice: &VoicePlace) -> Obj {
        let mut cfg = read_config_file(&self.data_dir)
            .ok()
            .and_then(|f| f.disk)
            .unwrap_or_default();

        // Credential env overlays (env wins over file).
        for (section, env_name) in [
            ("mistral", "MISTRAL_API_KEY"),
            ("cerebras", "CEREBRAS_API_KEY"),
            ("groq", "OMB_GROQ_API_KEY"),
            ("meta", "OMB_META_API_KEY"),
            ("deepseek", "OMB_DEEPSEEK_API_KEY"),
            ("greenference", "OMB_GREENFERENCE_API_KEY"),
            ("modelgo", "OMB_MODELGO_API_KEY"),
            ("xai", "XAI_API_KEY"),
            ("treg", "OMB_TREG_KEY"),
            ("postiz", "OMB_POSTIZ_API_KEY"),
            ("anthropic", "OMB_ANTHROPIC_API_KEY"),
            ("openai", "OMB_OPENAI_API_KEY"),
            ("openrouter", "OMB_OPENROUTER_API_KEY"),
            ("openaiCompat", "OPENAI_COMPAT_API_KEY"),
        ] {
            if let Some(v) = self.env_val(env_name) {
                set_nested_str(&mut cfg, section, "key", v);
            }
        }
        if let Some(v) = self.env_val("OMB_ANTHROPIC_API_URL") {
            set_nested_str(&mut cfg, "anthropic", "url", v);
        }
        if let Some(v) = self.env_val("OPENAI_COMPAT_URL") {
            set_nested_str(&mut cfg, "openaiCompat", "url", v);
        }
        if let Some(v) = self.env_val("OPENAI_COMPAT_MODEL") {
            set_nested_str(&mut cfg, "openaiCompat", "model", v);
        }
        if let Some(v) = self.env_val("OPENAI_COMPAT_PROVIDER") {
            set_nested_str(&mut cfg, "openaiCompat", "provider", v);
        }
        if let Some(v) = self.env_val("COMPOSIO_API_KEY") {
            set_nested_str(&mut cfg, "composio", "apiKey", v);
        }
        if let Some(v) = self.env_val("BOX_TOKEN") {
            set_nested_str(&mut cfg, "box", "token", v);
        }
        if let Some(v) = self.env_val("OPENCODE_API_KEY") {
            set_nested_str(&mut cfg, "opencodeGo", "apiKey", v);
        }
        if let Some(v) = self.env_val("OMB_TTS_KEY") {
            set_nested_str(&mut cfg, "tts", "key", v);
        }
        if let Some(preset) = self
            .env_val("OMB_TTS_DEFAULT_VOICE")
            .map(trim)
            .filter(|v| !v.is_empty())
        {
            let tts_obj = cfg.get("tts").and_then(Value::as_object);
            let cur_voice = tts_obj
                .and_then(|t| get_str(t, "voice"))
                .map(trim)
                .unwrap_or("");
            let cur_prov = tts_obj
                .and_then(|t| get_str(t, "provider"))
                .unwrap_or("elevenlabs");
            if cur_voice.is_empty() && cur_prov == "elevenlabs" {
                set_nested_str(&mut cfg, "tts", "voice", preset);
            }
        }
        if let Some(v) = self.env_val("OMB_FISH_AUDIO_API_KEY") {
            set_nested_str(&mut cfg, "tts", "fishKey", v);
        }
        if let Some(v) = self.env_val("OMB_GEMINI_API_KEY") {
            set_nested_str(&mut cfg, "tts", "geminiKey", v);
        }
        for (field, env_name) in [
            ("key", "OMB_JEV_API_KEY"),
            ("customKey", "OMB_CUSTOM_DECIDER_KEY"),
            ("openrouterKey", "OMB_OPENROUTER_DECIDER_KEY"),
            ("workersAiToken", "OMB_WORKERS_AI_TOKEN"),
        ] {
            if let Some(v) = self.env_val(env_name) {
                set_nested_str(&mut cfg, "decider", field, v);
            }
        }
        let live_raw = parse_live(cfg.get("live")).unwrap_or_default();
        let live_env = crate::live::live_config_with_env(live_raw, voice);
        if get_str(&live_env, "keyFor") == Some("fish") {
            let saved = trim(get_str(&live_env, "key").unwrap_or(""));
            let cur_fish = cfg
                .get("tts")
                .and_then(Value::as_object)
                .and_then(|t| get_str(t, "fishKey"))
                .map(trim)
                .unwrap_or("");
            if !saved.is_empty() && cur_fish.is_empty() {
                set_nested_str(&mut cfg, "tts", "fishKey", saved);
            }
        }
        cfg.insert("live".into(), Value::Object(live_env));
        for (field, env_name) in [
            ("key", "OMB_OPENAI_IMAGE_KEY"),
            ("customApiKey", "OMB_CUSTOM_IMAGE_KEY"),
            ("geminiKey", "OMB_GEMINI_IMAGE_KEY"),
        ] {
            if let Some(v) = self.env_val(env_name) {
                set_nested_str(&mut cfg, "imageGen", field, v);
            }
        }
        let env_admins = split_emails(self.env_val("OMB_SIGNIN_EMAILS").unwrap_or(""));
        let env_members = split_emails(self.env_val("OMB_SIGNIN_MEMBER_EMAILS").unwrap_or(""));
        if !env_admins.is_empty() || !env_members.is_empty() {
            let mut sign_in = cfg
                .get("signIn")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if !env_admins.is_empty() {
                sign_in.insert("admins".into(), json!(env_admins));
            }
            if !env_members.is_empty() {
                sign_in.insert("members".into(), json!(env_members));
            }
            cfg.insert("signIn".into(), Value::Object(sign_in));
        }
        cfg
    }

    /// `composio.configured(cfg)` (`server/composio.ts:149-151`).
    pub fn composio_configured(&self, voice: &VoicePlace) -> bool {
        let cfg = self.load_effective_config(voice);
        let has_key = nested_str(&cfg, "composio", "apiKey")
            .map(trim)
            .is_some_and(|k| !k.is_empty());
        let has_broker = self
            .env_val("OMB_COMPOSIO_BROKER_URL")
            .map(trim)
            .is_some_and(|u| !u.is_empty())
            && self
                .env_val("OMB_COMPOSIO_BROKER_TOKEN")
                .map(trim)
                .is_some_and(|t| !t.is_empty());
        has_key || has_broker
    }

    /// `syncCredentialEnv(patch)` (`server/config.ts:773-816`), keeping both `AppConfigState` and
    /// `VoicePlace` in sync with `config.json`.
    pub fn sync_credential_env(&mut self, patch: &Obj, voice: &mut VoicePlace) {
        let nested = |section: &str, key: &str| -> Option<&str> {
            patch
                .get(section)
                .and_then(Value::as_object)
                .and_then(|m| get_str(m, key))
        };
        let secrets = [
            (nested("xai", "key"), "XAI_API_KEY", true),
            (nested("mistral", "key"), "MISTRAL_API_KEY", false),
            (nested("cerebras", "key"), "CEREBRAS_API_KEY", false),
            (nested("treg", "key"), "OMB_TREG_KEY", false),
            (nested("postiz", "key"), "OMB_POSTIZ_API_KEY", false),
            (nested("groq", "key"), "OMB_GROQ_API_KEY", false),
            (
                nested("greenference", "key"),
                "OMB_GREENFERENCE_API_KEY",
                false,
            ),
            (nested("modelgo", "key"), "OMB_MODELGO_API_KEY", false),
            (nested("meta", "key"), "OMB_META_API_KEY", false),
            (nested("deepseek", "key"), "OMB_DEEPSEEK_API_KEY", true),
            (nested("anthropic", "key"), "OMB_ANTHROPIC_API_KEY", false),
            (
                nested("openaiCompat", "key"),
                "OPENAI_COMPAT_API_KEY",
                false,
            ),
            (nested("openai", "key"), "OMB_OPENAI_API_KEY", true),
            (nested("openrouter", "key"), "OMB_OPENROUTER_API_KEY", false),
            (nested("composio", "apiKey"), "COMPOSIO_API_KEY", false),
            (nested("box", "token"), "BOX_TOKEN", false),
            (nested("opencodeGo", "apiKey"), "OPENCODE_API_KEY", false),
            (nested("tts", "key"), "OMB_TTS_KEY", true),
            (nested("tts", "fishKey"), "OMB_FISH_AUDIO_API_KEY", true),
            (nested("tts", "geminiKey"), "OMB_GEMINI_API_KEY", true),
            (nested("decider", "key"), "OMB_JEV_API_KEY", false),
            (
                nested("decider", "customKey"),
                "OMB_CUSTOM_DECIDER_KEY",
                false,
            ),
            (
                nested("decider", "openrouterKey"),
                "OMB_OPENROUTER_DECIDER_KEY",
                false,
            ),
            (
                nested("decider", "workersAiToken"),
                "OMB_WORKERS_AI_TOKEN",
                false,
            ),
            (nested("imageGen", "key"), "OMB_OPENAI_IMAGE_KEY", false),
            (
                nested("imageGen", "customApiKey"),
                "OMB_CUSTOM_IMAGE_KEY",
                false,
            ),
            (
                nested("imageGen", "geminiKey"),
                "OMB_GEMINI_IMAGE_KEY",
                false,
            ),
            (nested("live", "key"), "OMB_OPENAI_LIVE_KEY", true),
        ];
        for (val, env_name, in_voice) in secrets {
            if let Some(v) = val {
                let next = (!v.is_empty()).then_some(v);
                self.set_env(env_name, next);
                if in_voice {
                    voice.set_env(env_name, next);
                }
            }
        }
        let settings = [
            (nested("openaiCompat", "url"), "OPENAI_COMPAT_URL", false),
            (nested("anthropic", "url"), "OMB_ANTHROPIC_API_URL", false),
            (
                nested("openaiCompat", "model"),
                "OPENAI_COMPAT_MODEL",
                false,
            ),
            (
                nested("openaiCompat", "provider"),
                "OPENAI_COMPAT_PROVIDER",
                false,
            ),
            (nested("live", "provider"), "OMB_LIVE_PROVIDER", true),
            (
                nested("live", "azureEndpoint"),
                "OMB_AZURE_OPENAI_LIVE_ENDPOINT",
                true,
            ),
            (
                nested("live", "azureDeployment"),
                "OMB_AZURE_OPENAI_LIVE_DEPLOYMENT",
                true,
            ),
            (
                nested("live", "customEndpoint"),
                "OMB_CUSTOM_LIVE_ENDPOINT",
                true,
            ),
            (nested("live", "customModel"), "OMB_CUSTOM_LIVE_MODEL", true),
        ];
        for (val, env_name, in_voice) in settings {
            if let Some(v) = val {
                let next = (!v.is_empty()).then_some(v);
                self.set_env(env_name, next);
                if in_voice {
                    voice.set_env(env_name, next);
                }
            }
        }
    }

    /// `configStatus()` (`server/index.ts:11578-11663`).
    pub fn config_status(
        &self,
        voice: &VoicePlace,
        banner: Option<&StoredBanner>,
    ) -> Result<Value, String> {
        let cfg = self.load_effective_config(voice);
        let voice_loaded = voice.load()?;
        let browser_engine = self.browser_engine_summary(&cfg)?;

        let mut out = Obj::new();
        out.insert("cloudStarter".into(), Value::Bool(false));
        out.insert("waitingForRoom".into(), Value::Bool(false));
        out.insert("pausedBots".into(), json!([]));
        out.insert(
            "pausedByPerson".into(),
            json!({ "bots": [], "departments": [] }),
        );
        out.insert("heldBots".into(), json!([]));

        out.insert("xai".into(), key_status(nested_str(&cfg, "xai", "key")));
        out.insert(
            "mistral".into(),
            key_status(nested_str(&cfg, "mistral", "key")),
        );
        out.insert(
            "cerebras".into(),
            key_status(nested_str(&cfg, "cerebras", "key")),
        );
        out.insert("groq".into(), key_status(nested_str(&cfg, "groq", "key")));
        out.insert(
            "greenference".into(),
            key_status(nested_str(&cfg, "greenference", "key")),
        );
        out.insert(
            "modelgo".into(),
            key_status(nested_str(&cfg, "modelgo", "key")),
        );
        out.insert("meta".into(), key_status(nested_str(&cfg, "meta", "key")));
        out.insert(
            "deepseek".into(),
            key_status(nested_str(&cfg, "deepseek", "key")),
        );
        out.insert("xResearch".into(), x_research_status(&self.env));
        out.insert("treg".into(), key_status(nested_str(&cfg, "treg", "key")));

        let mut postiz_obj = key_status_obj(nested_str(&cfg, "postiz", "key"));
        if let Some(url) = nested_str(&cfg, "postiz", "url").filter(|u| !u.is_empty()) {
            postiz_obj.insert("url".into(), Value::from(url));
        }
        out.insert("postiz".into(), Value::Object(postiz_obj));

        let mut anthropic_obj = key_status_obj(nested_str(&cfg, "anthropic", "key"));
        let every_claude = cfg
            .get("anthropic")
            .and_then(Value::as_object)
            .and_then(|m| m.get("everyClaudeBot"))
            .and_then(Value::as_bool)
            != Some(false);
        anthropic_obj.insert("everyClaudeBot".into(), Value::Bool(every_claude));
        out.insert("anthropic".into(), Value::Object(anthropic_obj));

        out.insert(
            "openai".into(),
            key_status(nested_str(&cfg, "openai", "key")),
        );
        out.insert(
            "openrouter".into(),
            key_status(nested_str(&cfg, "openrouter", "key")),
        );
        out.insert(
            "fleet".into(),
            json!({ "available": fleet_available(&self.data_dir, &self.env) }),
        );

        let boat_token = nested_str(&cfg, "box", "token")
            .map(trim)
            .filter(|t| !t.is_empty());
        let boat_included = self
            .env_val("OMB_CLOUD_BOAT_URL")
            .map(trim)
            .is_some_and(|u| !u.is_empty())
            && self
                .env_val("OMB_CLOUD_BOAT_TOKEN")
                .map(trim)
                .is_some_and(|t| !t.is_empty());
        let boat_configured = boat_token.is_some() || boat_included;

        let image_gen_val = avatar_image_status(&cfg);
        let images_ready = image_gen_val
            .get("ready")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let data_installed = data_engine_installed(&self.env);
        let email_available = self.data_dir.join("email.json.enc").exists();
        out.insert(
            "toolGroups".into(),
            available_tool_groups(
                boat_configured,
                data_installed,
                images_ready,
                email_available,
            ),
        );

        out.insert(
            "edition".into(),
            json!({ "edition": "oss", "features": [] }),
        );

        let mut budgets = Obj::new();
        if let Some(b) = cfg.get("budgets").and_then(Value::as_object) {
            if let Some(v) = b.get("monthlyUsd") {
                budgets.insert("monthlyUsd".into(), v.clone());
            }
            if let Some(v) = b.get("warnAtPercent") {
                budgets.insert("warnAtPercent".into(), v.clone());
            }
        }
        out.insert("budgets".into(), Value::Object(budgets));

        let billing_obj = cfg.get("billing").and_then(Value::as_object);
        let currency = billing_obj
            .and_then(|b| get_str(b, "currency"))
            .unwrap_or("USD");
        let prices = billing_obj
            .and_then(|b| b.get("prices"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut billing = Obj::new();
        billing.insert("currency".into(), Value::from(currency));
        billing.insert("prices".into(), Value::Object(prices));
        out.insert("billing".into(), Value::Object(billing));

        let dec_ret = decision_retention_days(
            cfg.get("decisions")
                .and_then(Value::as_object)
                .and_then(|d| d.get("retentionDays"))
                .and_then(Value::as_i64),
            &self.env,
        );
        out.insert("decisions".into(), json!({ "retentionDays": dec_ret }));

        let safety_floor_on = match self.env_val("OMB_SAFETY_FLOOR").map(trim) {
            Some("1") => true,
            Some("0") => false,
            _ => {
                cfg.get("safetyFloor")
                    .and_then(Value::as_object)
                    .and_then(|s| s.get("enabled"))
                    .and_then(Value::as_bool)
                    == Some(true)
            }
        };
        out.insert("safetyFloor".into(), json!({ "enabled": safety_floor_on }));

        let mut compat_obj = key_status_obj(nested_str(&cfg, "openaiCompat", "key"));
        compat_obj.insert(
            "url".into(),
            Value::from(nested_str(&cfg, "openaiCompat", "url").unwrap_or("")),
        );
        out.insert("openaiCompat".into(), Value::Object(compat_obj));

        let composio_key = nested_str(&cfg, "composio", "apiKey")
            .map(trim)
            .filter(|k| !k.is_empty());
        let composio_broker = self
            .env_val("OMB_COMPOSIO_BROKER_URL")
            .map(trim)
            .is_some_and(|u| !u.is_empty())
            && self
                .env_val("OMB_COMPOSIO_BROKER_TOKEN")
                .map(trim)
                .is_some_and(|t| !t.is_empty());
        let composio_mode = if composio_key.is_some() {
            "self-hosted"
        } else if composio_broker {
            "managed"
        } else {
            "unavailable"
        };
        let mut composio_obj = Obj::new();
        if composio_mode == "self-hosted"
            && let Some(last4) = key_hint(composio_key)
        {
            composio_obj.insert("last4".into(), Value::from(last4));
        }
        composio_obj.insert(
            "configured".into(),
            Value::Bool(composio_mode != "unavailable"),
        );
        composio_obj.insert("mode".into(), Value::from(composio_mode));
        out.insert("composio".into(), Value::Object(composio_obj));

        let mut box_obj = Obj::new();
        box_obj.insert("configured".into(), Value::Bool(boat_configured));
        if boat_token.is_none() && boat_included {
            box_obj.insert("included".into(), Value::Bool(true));
        } else if let Some(last4) = key_hint(boat_token) {
            box_obj.insert("last4".into(), Value::from(last4));
        }
        out.insert("box".into(), Value::Object(box_obj));

        let vps_alias = vps_ssh_alias(&cfg);
        let vps_servers = cfg
            .get("vpsServers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut vps_obj = Obj::new();
        vps_obj.insert("configured".into(), Value::Bool(vps_alias.is_some()));
        vps_obj.insert("sshAlias".into(), Value::from(vps_alias.unwrap_or("")));
        vps_obj.insert("servers".into(), Value::Array(vps_servers));
        out.insert("vps".into(), Value::Object(vps_obj));

        let mut opencode_obj = key_status_obj(nested_str(&cfg, "opencodeGo", "apiKey"));
        let provider_keys: Vec<Value> = open_code_provider_keys(&cfg)
            .into_iter()
            .map(|(k, _)| Value::from(k))
            .collect();
        opencode_obj.insert("providerKeys".into(), Value::Array(provider_keys));
        out.insert("opencodeGo".into(), Value::Object(opencode_obj));

        out.insert(
            "tts".into(),
            crate::voice::describe_voice(voice, &voice_loaded),
        );
        out.insert("decider".into(), describe_decider(&cfg, &self.env));
        out.insert("helpers".into(), describe_helpers(&cfg, &self.env));
        out.insert("imageGen".into(), image_gen_val);
        out.insert("savedKeys".into(), nested_key_status(&cfg));
        out.insert(
            "live".into(),
            crate::live::live_settings_for(voice, &voice_loaded),
        );

        let profile_cfg = cfg.get("profile").and_then(Value::as_object);
        let mut profile_obj = Obj::new();
        profile_obj.insert(
            "name".into(),
            Value::from(profile_cfg.and_then(|p| get_str(p, "name")).unwrap_or("")),
        );
        profile_obj.insert(
            "email".into(),
            Value::from(profile_cfg.and_then(|p| get_str(p, "email")).unwrap_or("")),
        );
        profile_obj.insert(
            "aboutMe".into(),
            Value::from(
                profile_cfg
                    .and_then(|p| get_str(p, "aboutMe"))
                    .unwrap_or(""),
            ),
        );
        if let Some(avatar) = profile_cfg
            .and_then(|p| get_str(p, "avatarUrl"))
            .filter(|a| !a.is_empty())
        {
            profile_obj.insert("avatarUrl".into(), Value::from(avatar));
        }
        out.insert("profile".into(), Value::Object(profile_obj));

        out.insert("managedPolicy".into(), Value::Null);
        out.insert(
            "language".into(),
            Value::from(get_str(&cfg, "language").unwrap_or("")),
        );
        out.insert(
            "computerName".into(),
            Value::from(get_str(&cfg, "computerName").unwrap_or("")),
        );
        out.insert(
            "everyBotRules".into(),
            Value::from(get_str(&cfg, "everyBotRules").unwrap_or("")),
        );

        let room_timeout = cfg
            .get("rooms")
            .and_then(Value::as_object)
            .and_then(|r| r.get("turnTimeoutMinutes"))
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_ROOM_TURN_TIMEOUT_MINUTES);
        out.insert(
            "rooms".into(),
            json!({ "turnTimeoutMinutes": room_timeout }),
        );

        let mcp_timeout = cfg
            .get("mcp")
            .and_then(Value::as_object)
            .and_then(|m| m.get("callTimeoutMinutes"))
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_MCP_CALL_TIMEOUT_MINUTES);
        out.insert("mcp".into(), json!({ "callTimeoutMinutes": mcp_timeout }));

        out.insert(
            "automaticRecovery".into(),
            cfg.get("automaticRecovery")
                .cloned()
                .unwrap_or_else(|| json!({ "enabled": false })),
        );

        let ckw = cfg.get("cacheKeepWarm").and_then(Value::as_object);
        let ckw_enabled = ckw.and_then(|c| c.get("enabled")).and_then(Value::as_bool) == Some(true);
        let ckw_window = ckw
            .and_then(|c| c.get("windowMinutes"))
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_CACHE_KEEPWARM_WINDOW_MINUTES);
        out.insert(
            "cacheKeepWarm".into(),
            json!({ "enabled": ckw_enabled, "windowMinutes": ckw_window }),
        );

        let new_bots = match cfg
            .get("newBots")
            .and_then(Value::as_object)
            .and_then(|n| get_str(n, "effort"))
            .filter(|e| !e.is_empty())
        {
            Some(effort) => json!({ "effort": effort }),
            None => json!({}),
        };
        out.insert("newBots".into(), new_bots);

        let mut threads_obj = Obj::new();
        threads_obj.insert(
            "maxConcurrentPerBot".into(),
            Value::from(max_concurrent_bot_threads(&cfg, &self.env)),
        );
        if let Some(max_bytes) = cfg
            .get("threads")
            .and_then(Value::as_object)
            .and_then(|t| t.get("eventLogMaxBytes"))
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
        {
            threads_obj.insert(
                "eventLogMaxBytes".into(),
                crate::js_text::number_value(max_bytes),
            );
        }
        if let Some(days) = cfg
            .get("threads")
            .and_then(Value::as_object)
            .and_then(|t| t.get("eventLogRetentionDays"))
            .and_then(Value::as_i64)
        {
            threads_obj.insert("eventLogRetentionDays".into(), Value::from(days));
        }
        out.insert("threads".into(), Value::Object(threads_obj));

        let lvm = cfg.get("localVm").and_then(Value::as_object);
        let mut lvm_obj = Obj::new();
        lvm_obj.insert(
            "mode".into(),
            Value::from(lvm.and_then(|v| get_str(v, "mode")).unwrap_or("shared")),
        );
        lvm_obj.insert(
            "maxInstances".into(),
            Value::from(
                lvm.and_then(|v| v.get("maxInstances"))
                    .and_then(Value::as_i64)
                    .unwrap_or(DEFAULT_LOCAL_VM_MAX_INSTANCES),
            ),
        );
        lvm_obj.insert(
            "idleTimeoutMinutes".into(),
            Value::from(
                lvm.and_then(|v| v.get("idleTimeoutMinutes"))
                    .and_then(Value::as_i64)
                    .unwrap_or(DEFAULT_LOCAL_VM_IDLE_TIMEOUT_MINUTES),
            ),
        );
        lvm_obj.insert(
            "preserveInstalledApps".into(),
            Value::Bool(
                lvm.and_then(|v| v.get("preserveInstalledApps"))
                    .and_then(Value::as_bool)
                    == Some(true),
            ),
        );
        out.insert("localVm".into(), Value::Object(lvm_obj));

        let feat = cfg.get("features").and_then(Value::as_object);
        let feat_bool_default_true = |key: &str| -> bool {
            feat.and_then(|f| f.get(key)).and_then(Value::as_bool) != Some(false)
        };
        let feat_bool_default_false = |key: &str| -> bool {
            feat.and_then(|f| f.get(key)).and_then(Value::as_bool) == Some(true)
        };
        let skill_review_steps = feat
            .and_then(|f| f.get("skillReviewSteps"))
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .map(|n| (n.round() as i64).clamp(MIN_SKILL_REVIEW_STEPS, MAX_SKILL_REVIEW_STEPS))
            .unwrap_or(DEFAULT_SKILL_REVIEW_STEPS);
        let skills_library = feat_bool_default_false("skillsLibrary");
        let share_learned_skills = if !skills_library {
            "off"
        } else {
            feat.and_then(|f| get_str(f, "shareLearnedSkills"))
                .filter(|s| matches!(*s, "off" | "ask" | "auto"))
                .unwrap_or("ask")
        };
        let mut features_obj = Obj::new();
        features_obj.insert(
            "skillAuthoring".into(),
            Value::Bool(feat_bool_default_true("skillAuthoring")),
        );
        features_obj.insert(
            "skillReview".into(),
            Value::Bool(feat_bool_default_false("skillReview")),
        );
        features_obj.insert("skillReviewSteps".into(), Value::from(skill_review_steps));
        features_obj.insert("skillsLibrary".into(), Value::Bool(skills_library));
        features_obj.insert(
            "shareLearnedSkills".into(),
            Value::from(share_learned_skills),
        );
        features_obj.insert(
            "showToolCalls".into(),
            Value::Bool(feat_bool_default_false("showToolCalls")),
        );
        features_obj.insert(
            "browser".into(),
            Value::Bool(feat_bool_default_true("browser")),
        );
        features_obj.insert(
            "sharedComputers".into(),
            Value::Bool(feat_bool_default_false("sharedComputers")),
        );
        features_obj.insert(
            "claudeUserMcp".into(),
            Value::Bool(feat_bool_default_false("claudeUserMcp")),
        );
        features_obj.insert(
            "claudeUserSkills".into(),
            Value::Bool(feat_bool_default_false("claudeUserSkills")),
        );
        features_obj.insert(
            "autoRecall".into(),
            Value::Bool(feat_bool_default_true("autoRecall")),
        );
        features_obj.insert(
            "roomMemoryCapture".into(),
            Value::Bool(feat_bool_default_false("roomMemoryCapture")),
        );
        features_obj.insert(
            "parallelRoomJobs".into(),
            Value::Bool(feat_bool_default_true("parallelRoomJobs")),
        );
        features_obj.insert(
            "savedSteps".into(),
            Value::Bool(feat_bool_default_true("savedSteps")),
        );
        features_obj.insert(
            "savedStepsHere".into(),
            Value::Bool(cfg!(target_os = "macos")),
        );
        features_obj.insert(
            "usbPhoneTakeover".into(),
            Value::Bool(feat_bool_default_false("usbPhoneTakeover")),
        );
        out.insert("features".into(), Value::Object(features_obj));

        let onb = cfg.get("onboarding").and_then(Value::as_object);
        let mut onboarding_obj = Obj::new();
        onboarding_obj.insert(
            "completedAt".into(),
            Value::from(onb.and_then(|o| get_str(o, "completedAt")).unwrap_or("")),
        );
        onboarding_obj.insert(
            "version".into(),
            Value::from(
                onb.and_then(|o| o.get("version"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            ),
        );
        onboarding_obj.insert(
            "reelSeen".into(),
            Value::Bool(onb.and_then(|o| o.get("reelSeen")).and_then(Value::as_bool) == Some(true)),
        );
        onboarding_obj.insert(
            "hintsSeen".into(),
            Value::Array(
                onb.and_then(|o| o.get("hintsSeen"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
        );
        if let Some(first) = onb
            .and_then(|o| get_str(o, "firstTurnAt"))
            .filter(|s| !s.is_empty())
        {
            onboarding_obj.insert("firstTurnAt".into(), Value::from(first));
        }
        out.insert("onboarding".into(), Value::Object(onboarding_obj));

        out.insert("browserEngine".into(), browser_engine);
        out.insert(
            "browserProfiles".into(),
            Value::Array(
                cfg.get("browserProfiles")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
        );

        let sign_in = cfg.get("signIn").and_then(Value::as_object);
        let mut sign_in_obj = Obj::new();
        sign_in_obj.insert(
            "admins".into(),
            Value::Array(
                sign_in
                    .and_then(|s| s.get("admins"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
        );
        sign_in_obj.insert(
            "members".into(),
            Value::Array(
                sign_in
                    .and_then(|s| s.get("members"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
        );
        out.insert("signIn".into(), Value::Object(sign_in_obj));

        out.insert(
            "membership".into(),
            json!({ "authority": "local", "pairingCodes": true }),
        );
        out.insert("workspaceBanner".into(), banner_summary(banner));
        Ok(Value::Object(out))
    }

    fn browser_engine_summary(&self, cfg: &Obj) -> Result<Value, String> {
        let engine = cfg
            .get("browserEngine")
            .and_then(Value::as_object)
            .and_then(|b| get_str(b, "engine"))
            .filter(|e| *e == "chrome")
            .unwrap_or("agent-browser");
        if engine == "chrome" {
            return Err(
                "browserEngine.engine = chrome probes local Chrome installation".to_owned(),
            );
        }
        if agent_browser_binary_present(&self.data_dir, &self.env) {
            return Err(
                "installed agent-browser binary probes version via child process".to_owned(),
            );
        }
        let egress = cfg
            .get("browserEngine")
            .and_then(Value::as_object)
            .and_then(|b| b.get("egress"))
            .and_then(Value::as_object);
        let proxy_val = egress.and_then(|e| get_str(e, "proxy"));
        let proxy_saved = proxy_val.is_some_and(|v| !trim(v).is_empty());
        let browser_enabled = cfg
            .get("features")
            .and_then(Value::as_object)
            .and_then(|f| f.get("browser"))
            .and_then(Value::as_bool)
            != Some(false);
        let proxy_configured =
            browser_enabled && proxy_val.is_some_and(|v| parse_socks5_proxy(v).is_some());
        let local_network = egress
            .and_then(|e| e.get("localNetwork"))
            .and_then(Value::as_bool)
            == Some(true);
        let mut out = Obj::new();
        out.insert("kind".into(), Value::from("unavailable"));
        out.insert(
            "reason".into(),
            Value::from("agent-browser is not installed on this machine yet"),
        );
        out.insert("installable".into(), Value::Bool(true));
        out.insert("myChrome".into(), Value::Bool(false));
        out.insert("engine".into(), Value::from("agent-browser"));
        if !self.desktop_managed {
            out.insert("serverSites".into(), Value::Bool(local_network));
        }
        if proxy_configured {
            out.insert("proxyConfigured".into(), Value::Bool(true));
        }
        if proxy_saved {
            out.insert("proxySaved".into(), Value::Bool(true));
        }
        Ok(Value::Object(out))
    }
}

/// `configForAccess(status, admin)` (`server/index.ts:11666-11680`).
pub fn config_for_access(status: Value, is_admin: bool) -> Value {
    if is_admin {
        return status;
    }
    let stripped = without_key_hints(status);
    let Value::Object(mut map) = stripped else {
        return stripped;
    };
    if let Some(Value::Object(ed)) = map.get("edition") {
        let mut next = Obj::new();
        if let Some(v) = ed.get("edition") {
            next.insert("edition".into(), v.clone());
        }
        if let Some(v) = ed.get("features") {
            next.insert("features".into(), v.clone());
        }
        map.insert("edition".into(), Value::Object(next));
    }
    map.insert("signIn".into(), json!({ "admins": [], "members": [] }));
    if let Some(live) = map.get("live").cloned() {
        map.insert("live".into(), crate::live::live_settings_for_client(&live));
    }
    map.shift_remove("everyBotRules");
    if let Some(vps_cfg) = map
        .get("vps")
        .and_then(Value::as_object)
        .and_then(|v| v.get("configured"))
        .and_then(Value::as_bool)
    {
        map.insert(
            "vps".into(),
            json!({ "configured": vps_cfg, "sshAlias": "", "servers": [] }),
        );
    }
    if let Some(oc_cfg) = map
        .get("opencodeGo")
        .and_then(Value::as_object)
        .and_then(|v| v.get("configured"))
        .and_then(Value::as_bool)
    {
        map.insert(
            "opencodeGo".into(),
            json!({ "configured": oc_cfg, "providerKeys": [] }),
        );
    }
    if let Some(Value::Object(prof)) = map.get("profile").cloned() {
        let mut next = Obj::new();
        next.insert(
            "name".into(),
            prof.get("name").cloned().unwrap_or_else(|| Value::from("")),
        );
        next.insert("email".into(), Value::from(""));
        if let Some(avatar) = prof
            .get("avatarUrl")
            .and_then(Value::as_str)
            .filter(|a| !a.is_empty())
        {
            next.insert("avatarUrl".into(), Value::from(avatar));
        }
        map.insert("profile".into(), Value::Object(next));
    }
    if let Some(Value::Array(profiles)) = map.get("browserProfiles").cloned() {
        let cleaned: Vec<Value> = profiles
            .into_iter()
            .map(|item| match item {
                Value::Object(mut p) => {
                    p.shift_remove("partitionId");
                    Value::Object(p)
                }
                other => other,
            })
            .collect();
        map.insert("browserProfiles".into(), Value::Array(cleaned));
    }
    Value::Object(map)
}

fn set_nested_str(cfg: &mut Obj, section: &str, key: &str, value: &str) {
    let mut sub = cfg
        .get(section)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    sub.insert(key.to_owned(), Value::from(value));
    cfg.insert(section.to_owned(), Value::Object(sub));
}

fn nested_str<'a>(cfg: &'a Obj, section: &str, key: &str) -> Option<&'a str> {
    cfg.get(section)
        .and_then(Value::as_object)
        .and_then(|m| get_str(m, key))
}

/// `keyHint(secret)` (`server/key-hint.ts:8-11`).
pub fn key_hint(secret: Option<&str>) -> Option<String> {
    let value = trim(secret?);
    let chars: Vec<char> = value.chars().collect();
    // JS `.length` is UTF-16 code units; keys are ASCII in practice, check UTF-16 length.
    if utf16_len(value) < HINT_MIN_LENGTH {
        return None;
    }
    let start = chars.len().saturating_sub(4);
    Some(chars[start..].iter().collect())
}

fn key_status_obj(secret: Option<&str>) -> Obj {
    let mut out = Obj::new();
    let configured = secret.is_some_and(|s| !trim(s).is_empty());
    out.insert("configured".into(), Value::Bool(configured));
    if let Some(last4) = key_hint(secret) {
        out.insert("last4".into(), Value::from(last4));
    }
    out
}

fn key_status(secret: Option<&str>) -> Value {
    Value::Object(key_status_obj(secret))
}

fn without_key_hints(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(without_key_hints).collect()),
        Value::Object(map) => {
            let mut out = Obj::new();
            for (k, v) in map {
                if k == "last4" {
                    continue;
                }
                out.insert(k, without_key_hints(v));
            }
            Value::Object(out)
        }
        other => other,
    }
}

fn nested_key_status(cfg: &Obj) -> Value {
    let live_obj = cfg.get("live").and_then(Value::as_object);
    let live_key = live_obj.and_then(crate::live::usable_live_key);
    let mut out = Obj::new();
    out.insert("ttsKey".into(), key_status(nested_str(cfg, "tts", "key")));
    out.insert(
        "fishAudioKey".into(),
        key_status(nested_str(cfg, "tts", "fishKey")),
    );
    out.insert(
        "geminiTtsKey".into(),
        key_status(nested_str(cfg, "tts", "geminiKey")),
    );
    out.insert(
        "jevApiKey".into(),
        key_status(nested_str(cfg, "decider", "key")),
    );
    out.insert(
        "openrouterDeciderKey".into(),
        key_status(nested_str(cfg, "decider", "openrouterKey")),
    );
    out.insert(
        "workersAiToken".into(),
        key_status(nested_str(cfg, "decider", "workersAiToken")),
    );
    out.insert(
        "customDeciderKey".into(),
        key_status(nested_str(cfg, "decider", "customKey")),
    );
    out.insert(
        "openaiImageApiKey".into(),
        key_status(nested_str(cfg, "imageGen", "key")),
    );
    out.insert(
        "customImageApiKey".into(),
        key_status(nested_str(cfg, "imageGen", "customApiKey")),
    );
    out.insert(
        "geminiImageApiKey".into(),
        key_status(nested_str(cfg, "imageGen", "geminiKey")),
    );
    out.insert("openaiLiveKey".into(), key_status(live_key.as_deref()));
    Value::Object(out)
}

fn x_research_status(env: &HashMap<String, String>) -> Value {
    let included = env
        .get("OMB_CLOUD_X_URL")
        .map(|s| trim(s))
        .is_some_and(|u| !u.is_empty())
        && env
            .get("OMB_CLOUD_X_TOKEN")
            .map(|s| trim(s))
            .is_some_and(|t| !t.is_empty());
    json!({ "included": included })
}

fn fleet_available(data_dir: &Path, env: &HashMap<String, String>) -> bool {
    let sock = env
        .get("OMB_FLEET_SOCKET")
        .map(|s| trim(s))
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("fleet.sock"));
    sock.exists()
}

fn data_engine_installed(env: &HashMap<String, String>) -> bool {
    let platform = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "win32"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let native = format!("@duckdb/node-bindings-{platform}-{arch}");
    let musl = format!("{native}-musl");
    let has_binding_in = |nm: &Path| -> bool {
        nm.join(&native).join("duckdb.node").exists() || nm.join(&musl).join("duckdb.node").exists()
    };
    let check_root = |root: &Path| -> bool {
        if has_binding_in(root) {
            return true;
        }
        // Mirror Node's `createRequire` resolution through `@duckdb/node-api` -> `@duckdb/node-bindings`
        // so pnpm's `.pnpm/.../node_modules/@duckdb/...` layout resolves identically.
        let Ok(api_dir) = std::fs::canonicalize(root.join("@duckdb/node-api")) else {
            return false;
        };
        let Some(api_nm) = api_dir.parent().and_then(Path::parent) else {
            return false;
        };
        let Ok(bindings_dir) = std::fs::canonicalize(api_nm.join("@duckdb/node-bindings")) else {
            return false;
        };
        let Some(bindings_nm) = bindings_dir.parent().and_then(Path::parent) else {
            return false;
        };
        has_binding_in(bindings_nm)
    };
    if let Some(dir) = env.get("OMB_DUCKDB_DIR").filter(|s| !s.is_empty()) {
        return check_root(&PathBuf::from(dir).join("node_modules"));
    }
    if let Some(res) = env.get("OMB_RESOURCES_PATH").filter(|s| !s.is_empty()) {
        let staged = PathBuf::from(res).join("duckdb");
        if staged.exists() {
            return check_root(&staged.join("node_modules"));
        }
    }
    if let Some(oracle) = env.get("OMB_ORACLE_DIR").filter(|s| !s.is_empty()) {
        return check_root(&PathBuf::from(oracle).join("node_modules"));
    }
    false
}

fn agent_browser_binary_present(data_dir: &Path, env: &HashMap<String, String>) -> bool {
    if let Some(override_path) = env
        .get("OMB_AGENT_BROWSER_PATH")
        .map(|s| trim(s))
        .filter(|s| !s.is_empty())
    {
        return Path::new(override_path).exists();
    }
    let pinned_dir = data_dir.join("tools/agent-browser");
    if pinned_dir.exists()
        && let Ok(entries) = std::fs::read_dir(&pinned_dir)
        && entries.flatten().any(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("agent-browser"))
        })
    {
        return true;
    }
    if let Some(path_var) = env.get("PATH") {
        for dir in std::env::split_paths(path_var) {
            let candidate = dir.join("agent-browser");
            if candidate.is_file() {
                return true;
            }
        }
    }
    false
}

fn available_tool_groups(meetings: bool, data: bool, images: bool, email: bool) -> Value {
    let mut groups = Vec::new();
    if meetings {
        groups.push(Value::from("meetings"));
    }
    if data {
        groups.push(Value::from("data"));
    }
    groups.push(Value::from("pages"));
    if images {
        groups.push(Value::from("images"));
    }
    if email {
        groups.push(Value::from("email"));
    }
    Value::Array(groups)
}

fn decision_retention_days(configured: Option<i64>, env: &HashMap<String, String>) -> i64 {
    if let Some(raw) = env.get("OMB_DECISION_RETENTION_DAYS").map(|s| trim(s))
        && !raw.is_empty()
        && let Ok(n) = raw.parse::<i64>()
        && (1..=MAX_DECISION_RETENTION_DAYS).contains(&n)
    {
        return n;
    }
    if let Some(n) = configured
        && (1..=MAX_DECISION_RETENTION_DAYS).contains(&n)
    {
        return n;
    }
    DEFAULT_DECISION_RETENTION_DAYS
}

fn default_bot_threads(env: &HashMap<String, String>) -> i64 {
    if env.get("OMB_ENGINE_MEMORY").map(String::as_str) != Some("0") {
        return MAX_CONCURRENT_BOT_THREADS;
    }
    let bytes = crate::claude::box_memory_bytes();
    let per = 2.0 * 1024.0 * 1024.0 * 1024.0;
    let computed = ((bytes as f64) / per).round() as i64;
    computed.clamp(DEFAULT_THREADS_FLOOR, MAX_CONCURRENT_BOT_THREADS)
}

fn max_concurrent_bot_threads(cfg: &Obj, env: &HashMap<String, String>) -> i64 {
    cfg.get("threads")
        .and_then(Value::as_object)
        .and_then(|t| t.get("maxConcurrentPerBot"))
        .and_then(Value::as_i64)
        .unwrap_or_else(|| default_bot_threads(env))
}

/// `isValidSshAlias` (`server/vps-config.ts:4-8`).
pub fn is_valid_ssh_alias(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn vps_ssh_alias(cfg: &Obj) -> Option<&str> {
    nested_str(cfg, "vps", "sshAlias").filter(|a| is_valid_ssh_alias(a))
}

fn is_valid_opencode_key_name(name: &str) -> bool {
    if name.len() > 70 {
        return false;
    }
    let Some(prefix) = name
        .strip_suffix("_API_KEY")
        .or_else(|| name.strip_suffix("_KEY"))
        .or_else(|| name.strip_suffix("_TOKEN"))
    else {
        return false;
    };
    !prefix.is_empty()
        && prefix.len() <= 60
        && prefix.as_bytes()[0].is_ascii_uppercase()
        && prefix
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn is_valid_opencode_key_value(value: &str) -> bool {
    (1..=4096).contains(&value.len()) && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn open_code_provider_key_name_refusal(name: &str) -> Option<String> {
    if !is_valid_opencode_key_name(name) {
        return Some("Use the name the provider reads its key from: capitals, ending in _API_KEY, _KEY or _TOKEN, such as VENICE_API_KEY.".to_owned());
    }
    if name == "OPENCODE_API_KEY" {
        return Some("Save the OpenCode key in the OpenCode API key box instead.".to_owned());
    }
    let reserved = name.starts_with("OPENCODE_")
        || name.starts_with("OMB_")
        || WORKSPACE_CREDENTIAL_ENV.contains(&name)
        || (PROVIDER_CREDENTIAL_ENV.contains(&name) && !OPENCODE_PROVIDER_ENV.contains(&name));
    reserved.then(|| {
        format!("OpenMaus keeps {name} for itself, so OpenCode can't be given it here. Put this key in opencode.json instead.")
    })
}

fn open_code_provider_keys(cfg: &Obj) -> Vec<(String, String)> {
    let Some(saved) = cfg
        .get("opencodeGo")
        .and_then(Value::as_object)
        .and_then(|o| o.get("providerKeys"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut keys: Vec<(&str, &str)> = saved
        .iter()
        .filter_map(|(k, v)| Some((k.as_str(), v.as_str()?)))
        .filter(|(k, v)| {
            open_code_provider_key_name_refusal(k).is_none() && is_valid_opencode_key_value(v)
        })
        .collect();
    keys.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
    keys.truncate(OPENCODE_PROVIDER_KEY_LIMIT);
    keys.into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn merge_open_code_provider_keys(cfg: &Obj, change: &Obj) -> Result<Obj, String> {
    let mut map: HashMap<String, String> = open_code_provider_keys(cfg).into_iter().collect();
    for (name, val) in change {
        let Some(raw) = val.as_str() else {
            return Err("opencodeGo.providerKeys must map names to strings".to_owned());
        };
        let value = trim(raw);
        if value.is_empty() {
            map.remove(name);
            continue;
        }
        if let Some(refusal) = open_code_provider_key_name_refusal(name) {
            return Err(refusal);
        }
        if !is_valid_opencode_key_value(value) {
            return Err(
                "That doesn't look like a key. Paste only the key, with no spaces.".to_owned(),
            );
        }
        map.insert(name.clone(), value.to_owned());
    }
    if map.len() > OPENCODE_PROVIDER_KEY_LIMIT {
        return Err(format!(
            "OpenCode can hold up to {OPENCODE_PROVIDER_KEY_LIMIT} provider keys. Remove one you no longer use, then add this one."
        ));
    }
    let mut entries: Vec<(String, String)> = map.into_iter().collect();
    entries.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
    Ok(entries
        .into_iter()
        .map(|(k, v)| (k, Value::from(v)))
        .collect())
}

// --- Decider / Helpers status ---

fn is_workers_ai_account_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_custom_decider_endpoint_safe(base_url: &str) -> bool {
    let trimmed = trim(base_url);
    let Ok(url) = url::Url::parse(trimmed) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some_and(|p| !p.is_empty()) {
        return false;
    }
    let host = url.host_str().unwrap_or("");
    let loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]");
    url.scheme() == "https" || (url.scheme() == "http" && loopback)
}

fn shared_openrouter_key(cfg: &Obj) -> Option<&str> {
    let base = nested_str(cfg, "decider", "openrouterBaseUrl")
        .map(trim)
        .filter(|s| !s.is_empty());
    if base.is_some_and(|b| b != OPENROUTER_DEFAULT_BASE_URL) {
        return None;
    }
    nested_str(cfg, "openrouter", "key")
        .map(trim)
        .filter(|k| !k.is_empty())
}

struct HelperAccountInfo {
    provider: &'static str,
    included: bool,
    key_source: Option<&'static str>,
}

fn decider_included_here(env: &HashMap<String, String>) -> bool {
    env.get("OMB_CLOUD_DECIDER_URL")
        .map(|s| trim(s))
        .is_some_and(|u| !u.is_empty())
        && env
            .get("OMB_CLOUD_DECIDER_TOKEN")
            .map(|s| trim(s))
            .is_some_and(|t| !t.is_empty())
}

fn jev_account(cfg: &Obj) -> Option<HelperAccountInfo> {
    nested_str(cfg, "decider", "key")
        .map(trim)
        .filter(|k| !k.is_empty())
        .map(|_| HelperAccountInfo {
            provider: "jev",
            included: false,
            key_source: None,
        })
}

fn workers_ai_account(cfg: &Obj) -> Option<HelperAccountInfo> {
    let token = nested_str(cfg, "decider", "workersAiToken")
        .map(trim)
        .filter(|k| !k.is_empty())?;
    let _ = token;
    let account_id = nested_str(cfg, "decider", "workersAiAccountId")
        .map(trim)
        .filter(|id| is_workers_ai_account_id(id))?;
    let _ = account_id;
    Some(HelperAccountInfo {
        provider: "workersai",
        included: false,
        key_source: None,
    })
}

fn custom_decider_account(cfg: &Obj) -> Option<HelperAccountInfo> {
    let key = nested_str(cfg, "decider", "customKey")
        .map(trim)
        .filter(|k| !k.is_empty())?;
    let _ = key;
    let base = nested_str(cfg, "decider", "customBaseUrl")
        .map(trim)
        .filter(|u| is_custom_decider_endpoint_safe(u))?;
    let _ = base;
    Some(HelperAccountInfo {
        provider: "custom",
        included: false,
        key_source: None,
    })
}

fn openrouter_decider_account(cfg: &Obj) -> Option<HelperAccountInfo> {
    if nested_str(cfg, "decider", "openrouterKey")
        .map(trim)
        .is_some_and(|k| !k.is_empty())
    {
        return Some(HelperAccountInfo {
            provider: "openrouter",
            included: false,
            key_source: Some("own"),
        });
    }
    if shared_openrouter_key(cfg).is_some() {
        return Some(HelperAccountInfo {
            provider: "openrouter",
            included: false,
            key_source: Some("shared"),
        });
    }
    None
}

fn gemini_decider_account(cfg: &Obj) -> Option<HelperAccountInfo> {
    let tok = nested_str(cfg, "tts", "geminiKey")
        .map(trim)
        .filter(|k| !k.is_empty())
        .or_else(|| {
            nested_str(cfg, "imageGen", "geminiKey")
                .map(trim)
                .filter(|k| !k.is_empty())
        })?;
    let _ = tok;
    Some(HelperAccountInfo {
        provider: "gemini",
        included: false,
        key_source: None,
    })
}

fn decider_account(cfg: &Obj, env: &HashMap<String, String>) -> Option<HelperAccountInfo> {
    if nested_str(cfg, "decider", "provider") == Some("custom") {
        return custom_decider_account(cfg);
    }
    jev_account(cfg)
        .or_else(|| workers_ai_account(cfg))
        .or_else(|| {
            decider_included_here(env).then_some(HelperAccountInfo {
                provider: "jev",
                included: true,
                key_source: None,
            })
        })
        .or_else(|| openrouter_decider_account(cfg))
        .or_else(|| gemini_decider_account(cfg))
}

fn helpers_on(cfg: &Obj, account: Option<&HelperAccountInfo>) -> bool {
    let Some(account) = account else {
        return false;
    };
    if nested_str(cfg, "decider", "provider") == Some("off") {
        return false;
    }
    let enabled = cfg
        .get("decider")
        .and_then(Value::as_object)
        .and_then(|d| d.get("enabled"))
        .and_then(Value::as_bool);
    if account.included {
        enabled != Some(false)
    } else {
        enabled == Some(true)
    }
}

fn describe_decider(cfg: &Obj, env: &HashMap<String, String>) -> Value {
    let account = decider_account(cfg, env);
    let draft = match nested_str(cfg, "decider", "provider") {
        Some("openrouter") => "openrouter",
        Some("custom") => "custom",
        _ => "jev",
    };
    let provider = account.as_ref().map_or(draft, |a| a.provider);
    let chosen_jev = nested_str(cfg, "decider", "provider") == Some("jev")
        && provider == "openrouter"
        && account.as_ref().and_then(|a| a.key_source) == Some("shared");
    let chosen_or =
        nested_str(cfg, "decider", "provider") == Some("openrouter") && provider == "gemini";
    let mut out = Obj::new();
    out.insert("provider".into(), Value::from(provider));
    if chosen_jev {
        out.insert("chosen".into(), Value::from("jev"));
    } else if chosen_or {
        out.insert("chosen".into(), Value::from("openrouter"));
    }
    if provider == "openrouter" {
        let model = nested_str(cfg, "decider", "openrouterModel")
            .map(trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(OPENROUTER_DEFAULT_MODEL);
        let api = if nested_str(cfg, "decider", "openrouterModel")
            .map(trim)
            .is_none_or(str::is_empty)
        {
            "chat"
        } else if nested_str(cfg, "decider", "openrouterApi") == Some("decisions") {
            "decisions"
        } else {
            "chat"
        };
        out.insert("model".into(), Value::from(model));
        out.insert("api".into(), Value::from(api));
    }
    if provider == "custom" {
        let model = nested_str(cfg, "decider", "customModel")
            .map(trim)
            .unwrap_or("");
        let api = match nested_str(cfg, "decider", "customApi") {
            Some("decisions") => "decisions",
            Some("chat") => "chat",
            _ => "systemone",
        };
        let base_url = nested_str(cfg, "decider", "customBaseUrl")
            .map(trim)
            .unwrap_or("");
        out.insert("model".into(), Value::from(model));
        out.insert("api".into(), Value::from(api));
        out.insert("baseUrl".into(), Value::from(base_url));
    }
    out.insert("configured".into(), Value::Bool(account.is_some()));
    if let Some(src) = account.as_ref().and_then(|a| a.key_source) {
        out.insert("keySource".into(), Value::from(src));
    }
    if provider == "openrouter" && shared_openrouter_key(cfg).is_some() {
        out.insert("sharedKey".into(), Value::Bool(true));
    }
    if account.as_ref().is_some_and(|a| a.included) {
        out.insert("included".into(), Value::Bool(true));
    }
    out.insert(
        "enabled".into(),
        Value::Bool(helpers_on(cfg, account.as_ref())),
    );
    let room_routing = cfg
        .get("decider")
        .and_then(Value::as_object)
        .and_then(|d| d.get("jobs"))
        .and_then(Value::as_object)
        .and_then(|j| j.get("roomRouting"))
        .and_then(Value::as_bool)
        != Some(false);
    out.insert("jobs".into(), json!({ "roomRouting": room_routing }));
    Value::Object(out)
}

fn describe_helpers(cfg: &Obj, env: &HashMap<String, String>) -> Value {
    let ext_account = workers_ai_account(cfg)
        .or_else(|| {
            decider_included_here(env).then_some(HelperAccountInfo {
                provider: "jev",
                included: true,
                key_source: None,
            })
        })
        .or_else(|| openrouter_decider_account(cfg));
    let mut extraction = Obj::new();
    if let Some(ref acc) = ext_account {
        extraction.insert("provider".into(), Value::from(acc.provider));
        if acc.included {
            extraction.insert("included".into(), Value::Bool(true));
        }
    }
    extraction.insert(
        "ready".into(),
        Value::Bool(helpers_on(cfg, ext_account.as_ref())),
    );

    let mut out = Obj::new();
    out.insert(
        "own".into(),
        json!({
            "jev": nested_str(cfg, "decider", "key").is_some_and(|k| !trim(k).is_empty()),
            "workersAi": nested_str(cfg, "decider", "workersAiToken").is_some_and(|k| !trim(k).is_empty()),
            "openrouter": nested_str(cfg, "decider", "openrouterKey").is_some_and(|k| !trim(k).is_empty()),
        }),
    );
    if shared_openrouter_key(cfg).is_some() {
        out.insert("sharedKey".into(), Value::Bool(true));
    }
    if let Some(acc_id) = nested_str(cfg, "decider", "workersAiAccountId")
        .map(trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("workersAiAccountId".into(), Value::from(acc_id));
    }
    out.insert("extraction".into(), Value::Object(extraction));
    Value::Object(out)
}

// --- Image generation status ---

fn image_default_model(provider: &str) -> &'static str {
    match provider {
        "openai" => "gpt-image-2",
        "xai" => "grok-imagine-image-2.0",
        "gemini" => "gemini-2.5-flash-image",
        "openrouter" => "google/gemini-2.5-flash-image",
        "higgsfield" => "nano_banana_pro",
        _ => "",
    }
}

fn looks_like_api_key(value: &str) -> bool {
    let v = trim(value);
    if v.len() < 20 {
        return false;
    }
    let prefixes = [
        "sk-", "xai-", "AIza", "gsk_", "r8_", "hf_", "ghp_", "gho_", "boat_", "box_",
    ];
    prefixes.iter().any(|p| v.starts_with(p))
}

const IMAGE_URL_ERROR: &str = "Use an HTTPS API base URL, or HTTP for a local router, without passwords, query parameters or fragments";

fn normalize_image_generation_url(raw: &str) -> Result<String, &'static str> {
    if utf16_len(raw) > 2048 {
        return Err(IMAGE_URL_ERROR);
    }
    let trimmed = trim(raw);
    let mut url = url::Url::parse(trimmed).map_err(|_| IMAGE_URL_ERROR)?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(IMAGE_URL_ERROR);
    }
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let ipv4: Option<[u8; 4]> = host
        .parse::<std::net::Ipv4Addr>()
        .ok()
        .map(|ip| ip.octets());
    let local = host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host == "host.docker.internal"
        || host == "host.containers.internal"
        || host == "[::1]"
        || (host.starts_with("[fc") || host.starts_with("[fd"))
            && host.len() >= 6
            && host.as_bytes()[3].is_ascii_hexdigit()
            && host.as_bytes()[4].is_ascii_hexdigit()
            && host.as_bytes()[5] == b':'
        || ipv4.is_some_and(|[a, b, ..]| {
            a == 127 || a == 10 || (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b))
        });
    if url.scheme() != "https" && !(url.scheme() == "http" && local) {
        return Err(IMAGE_URL_ERROR);
    }
    if ipv4.is_some_and(|[a, b, ..]| a == 0 || (a == 169 && b == 254)) {
        return Err(IMAGE_URL_ERROR);
    }
    let stripped_path = url
        .path()
        .trim_end_matches('/')
        .strip_suffix("/images/generations")
        .unwrap_or_else(|| url.path().trim_end_matches('/'))
        .to_owned();
    url.set_path(&stripped_path);
    let mut normalized = url.to_string();
    while normalized.ends_with('/') {
        normalized.pop();
    }
    Ok(normalized)
}

fn custom_image_url(cfg: &Obj) -> String {
    nested_str(cfg, "imageGen", "customUrl")
        .map(trim)
        .filter(|u| !u.is_empty())
        .and_then(|u| normalize_image_generation_url(u).ok())
        .unwrap_or_default()
}

fn image_provider_key<'a>(cfg: &'a Obj, provider: &str) -> &'a str {
    let raw = match provider {
        "openai" => nested_str(cfg, "imageGen", "key"),
        "xai" => nested_str(cfg, "xai", "key"),
        "gemini" => nested_str(cfg, "imageGen", "geminiKey"),
        "openrouter" => nested_str(cfg, "openrouter", "key"),
        "custom" => nested_str(cfg, "imageGen", "customApiKey"),
        _ => None,
    };
    raw.map(trim).unwrap_or("")
}

fn image_slot_configured(cfg: &Obj, provider: &str, model: &str) -> bool {
    if model.is_empty() {
        return false;
    }
    match provider {
        "custom" => !custom_image_url(cfg).is_empty(),
        "higgsfield" => false,
        _ => !image_provider_key(cfg, provider).is_empty(),
    }
}

fn avatar_image_status(cfg: &Obj) -> Value {
    let keys: HashSet<&str> = IMAGE_PROVIDERS
        .iter()
        .map(|p| image_provider_key(cfg, p))
        .filter(|k| !k.is_empty())
        .collect();
    let usable = |model: Option<&str>| -> String {
        let id = model.map(trim).unwrap_or("");
        if id.is_empty() || keys.contains(id) || looks_like_api_key(id) {
            String::new()
        } else {
            id.to_owned()
        }
    };
    let resolve_slot = |provider: &str, model: Option<&str>| -> (String, String) {
        let mut m = usable(model);
        if m.is_empty() && provider == "custom" {
            m = usable(nested_str(cfg, "imageGen", "customModel"));
        }
        if m.is_empty() {
            m = image_default_model(provider).to_owned();
        }
        (provider.to_owned(), m)
    };
    let ig = cfg.get("imageGen").and_then(Value::as_object);
    let primary = if let Some(saved) = ig.and_then(|m| m.get("primary")).and_then(Value::as_object)
        && let Some(p) = get_str(saved, "provider").filter(|p| IMAGE_PROVIDERS.contains(p))
    {
        resolve_slot(p, get_str(saved, "model"))
    } else {
        let legacy_p = ig
            .and_then(|m| get_str(m, "provider"))
            .filter(|p| matches!(*p, "openai" | "xai" | "custom"))
            .unwrap_or("openai");
        resolve_slot(legacy_p, None)
    };
    let fallback = ig
        .and_then(|m| m.get("fallback"))
        .and_then(Value::as_object)
        .and_then(|saved| {
            let p = get_str(saved, "provider").filter(|p| IMAGE_PROVIDERS.contains(p))?;
            let slot = resolve_slot(p, get_str(saved, "model"));
            (slot != primary).then_some(slot)
        });
    let primary_cfg = image_slot_configured(cfg, &primary.0, &primary.1);
    let fallback_cfg = fallback
        .as_ref()
        .is_some_and(|(p, m)| image_slot_configured(cfg, p, m));
    let custom_model = if primary.0 == "custom" {
        primary.1.as_str()
    } else if let Some((ref fp, ref fm)) = fallback
        && fp == "custom"
    {
        fm.as_str()
    } else {
        ""
    };
    let mut out = Obj::new();
    out.insert("provider".into(), Value::from(primary.0.as_str()));
    out.insert("configured".into(), Value::Bool(primary_cfg));
    out.insert("model".into(), Value::from(primary.1.as_str()));
    out.insert(
        "primary".into(),
        json!({
            "provider": primary.0,
            "model": primary.1,
            "configured": primary_cfg,
        }),
    );
    out.insert(
        "fallback".into(),
        match fallback {
            Some((ref fp, ref fm)) => json!({
                "provider": fp,
                "model": fm,
                "configured": fallback_cfg,
            }),
            None => Value::Null,
        },
    );
    out.insert("ready".into(), Value::Bool(primary_cfg || fallback_cfg));
    out.insert(
        "maxPerTurn".into(),
        Value::from(
            ig.and_then(|m| m.get("maxPerTurn"))
                .and_then(Value::as_i64)
                .unwrap_or(IMAGE_MAX_PER_TURN_DEFAULT),
        ),
    );
    if let Some(c) = ig
        .and_then(|m| get_str(m, "complexity"))
        .filter(|c| IMAGE_COMPLEXITIES.contains(c))
    {
        out.insert("complexity".into(), Value::from(c));
    }
    out.insert("customUrl".into(), Value::from(custom_image_url(cfg)));
    out.insert("customModel".into(), Value::from(custom_model));
    out.insert(
        "openaiConfigured".into(),
        Value::Bool(!image_provider_key(cfg, "openai").is_empty()),
    );
    out.insert(
        "xaiConfigured".into(),
        Value::Bool(!image_provider_key(cfg, "xai").is_empty()),
    );
    out.insert(
        "customKeyConfigured".into(),
        Value::Bool(!image_provider_key(cfg, "custom").is_empty()),
    );
    out.insert(
        "geminiConfigured".into(),
        Value::Bool(!image_provider_key(cfg, "gemini").is_empty()),
    );
    out.insert(
        "openrouterConfigured".into(),
        Value::Bool(!image_provider_key(cfg, "openrouter").is_empty()),
    );
    Value::Object(out)
}

// --- Browser egress & CDP validators ---

fn parse_socks5_proxy(value: &str) -> Option<(String, u16)> {
    let trimmed = trim(value);
    let rest = trimmed.strip_prefix("socks5://")?;
    let (host, port_str) = if let Some(after_open) = rest.strip_prefix('[') {
        let (h, tail) = after_open.split_once("]:")?;
        let ip: IpAddr = h.parse().ok()?;
        if !ip.is_ipv6() {
            return None;
        }
        (h, tail)
    } else {
        let (h, p) = rest.rsplit_once(':')?;
        if h.is_empty() || h.len() > 253 {
            return None;
        }
        let ok = h.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
        if !ok {
            return None;
        }
        (h, p)
    };
    if !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = port_str.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some((host.to_owned(), port))
}

fn parse_allow_entry(entry: &str) -> Option<()> {
    let s = trim(entry);
    if s.is_empty() || s.len() > 64 {
        return None;
    }
    if let Some((ip_part, prefix_part)) = s.split_once('/') {
        let ip: IpAddr = ip_part.parse().ok()?;
        if !prefix_part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let prefix: u8 = prefix_part.parse().ok()?;
        let max = if ip.is_ipv4() { 32 } else { 128 };
        return (prefix <= max).then_some(());
    }
    if let Some(after_open) = s.strip_prefix('[') {
        let (ip_part, port_part) = after_open.split_once("]:")?;
        let ip: IpAddr = ip_part.parse().ok()?;
        if !ip.is_ipv6() {
            return None;
        }
        let port: u16 = port_part.parse().ok()?;
        return (port > 0).then_some(());
    }
    if s.parse::<IpAddr>().is_ok() {
        return Some(());
    }
    if let Some((ip_part, port_part)) = s.rsplit_once(':') {
        let ip: IpAddr = ip_part.parse().ok()?;
        if !ip.is_ipv4() {
            return None;
        }
        let port: u16 = port_part.parse().ok()?;
        return (port > 0).then_some(());
    }
    None
}

fn is_valid_cdp_target(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    if value.len() <= 5 && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse::<u16>().is_ok_and(|p| p >= 1);
    }
    let lower = value.to_ascii_lowercase();
    let has_scheme = lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ws://")
        || lower.starts_with("wss://");
    has_scheme && !value.chars().any(char::is_whitespace) && value.len() > 7
}

// --- Sign-in env helpers ---

fn split_emails(value: &str) -> Vec<String> {
    value
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(|entry| trim(entry).to_ascii_lowercase())
        .filter(|entry| !entry.is_empty())
        .collect()
}

fn sign_in_env_refusal(asked: Option<&Obj>, env: &HashMap<String, String>) -> Option<String> {
    let asked = asked?;
    let same = |a: Vec<String>, b: Vec<String>| {
        let mut sa: Vec<String> = a.into_iter().collect::<HashSet<_>>().into_iter().collect();
        let mut sb: Vec<String> = b.into_iter().collect::<HashSet<_>>().into_iter().collect();
        sa.sort();
        sb.sort();
        sa == sb
    };
    for (list, env_name, role_text) in [
        ("admins", "OMB_SIGNIN_EMAILS", "as an admin"),
        ("members", "OMB_SIGNIN_MEMBER_EMAILS", "as a member"),
    ] {
        let fixed = split_emails(env.get(env_name).map(String::as_str).unwrap_or(""));
        if fixed.is_empty() {
            continue;
        }
        let Some(wanted_arr) = asked.get(list).and_then(Value::as_array) else {
            continue;
        };
        let joined: String = wanted_arr
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(",");
        let wanted = split_emails(&joined);
        if same(wanted, fixed) {
            continue;
        }
        return Some(format!(
            "{env_name} is set where this server starts (its .env), and it decides who may sign in {role_text}, so this change would not take effect. Change {env_name} there, or remove it to manage this list here."
        ));
    }
    None
}

// --- Patch parsing & validation (`parseConfigPatchForPerson`) ---

#[derive(Debug)]
pub enum PatchFailure {
    Http { status: u16, body: Value },
    NotPorted(String),
}

fn bad_req(msg: impl Into<String>) -> PatchFailure {
    PatchFailure::Http {
        status: 400,
        body: json!({ "error": msg.into() }),
    }
}

fn conflict(msg: impl Into<String>) -> PatchFailure {
    PatchFailure::Http {
        status: 409,
        body: json!({ "error": msg.into() }),
    }
}

fn zod_received(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn bad_enum(path: &str, allowed: &[&str]) -> PatchFailure {
    let opts = allowed
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join("|");
    bad_req(format!("{path} Invalid option: expected one of {opts}"))
}

fn as_int_in(v: &Value, min: i64, max: i64, path: &str) -> Result<i64, PatchFailure> {
    let Some(f) = v.as_f64() else {
        return Err(bad_req(format!(
            "{path} Invalid input: expected number, received {}",
            zod_received(v)
        )));
    };
    if !f.is_finite() || f.fract() != 0.0 {
        return Err(bad_req(format!(
            "{path} Invalid input: expected int, received number"
        )));
    }
    let n = f as i64;
    if n < min {
        return Err(bad_req(format!(
            "{path} Too small: expected number to be >={min}"
        )));
    }
    if n > max {
        return Err(bad_req(format!(
            "{path} Too big: expected number to be <={max}"
        )));
    }
    Ok(n)
}

fn as_num_in(v: &Value, min: f64, max: f64, path: &str) -> Result<f64, PatchFailure> {
    let Some(f) = v.as_f64() else {
        return Err(bad_req(format!(
            "{path} Invalid input: expected number, received {}",
            zod_received(v)
        )));
    };
    if !f.is_finite() {
        return Err(bad_req(format!(
            "{path} Invalid input: expected number, received number"
        )));
    }
    if f < min {
        return Err(bad_req(format!(
            "{path} Too small: expected number to be >={min}"
        )));
    }
    if f > max {
        return Err(bad_req(format!(
            "{path} Too big: expected number to be <={max}"
        )));
    }
    Ok(f)
}

fn as_bool_field(v: &Value, path: &str) -> Result<bool, PatchFailure> {
    v.as_bool().ok_or_else(|| {
        bad_req(format!(
            "{path} Invalid input: expected boolean, received {}",
            zod_received(v)
        ))
    })
}

fn as_str_field<'a>(v: &'a Value, path: &str) -> Result<&'a str, PatchFailure> {
    v.as_str().ok_or_else(|| {
        bad_req(format!(
            "{path} Invalid input: expected string, received {}",
            zod_received(v)
        ))
    })
}

fn as_obj_field<'a>(v: &'a Value, path: &str) -> Result<&'a Obj, PatchFailure> {
    v.as_object().ok_or_else(|| {
        bad_req(format!(
            "{path} Invalid input: expected object, received {}",
            zod_received(v)
        ))
    })
}

fn as_record_field<'a>(v: &'a Value, path: &str) -> Result<&'a Obj, PatchFailure> {
    v.as_object().ok_or_else(|| {
        bad_req(format!(
            "{path} Invalid input: expected record, received {}",
            zod_received(v)
        ))
    })
}

fn as_array_field<'a>(v: &'a Value, path: &str) -> Result<&'a Vec<Value>, PatchFailure> {
    v.as_array().ok_or_else(|| {
        bad_req(format!(
            "{path} Invalid input: expected array, received {}",
            zod_received(v)
        ))
    })
}

fn reorder_tts_object(map: &Obj) -> Obj {
    const TTS_KEY_ORDER: &[&str] = &[
        "key",
        "fishKey",
        "geminiKey",
        "voice",
        "provider",
        "baseUrl",
        "model",
        "hearWith",
        "hearLanguage",
        "fishModel",
        "everyReply",
    ];
    let mut out = Obj::new();
    for key in TTS_KEY_ORDER {
        if let Some(val) = map.get(*key) {
            out.insert((*key).to_owned(), val.clone());
        }
    }
    for (k, v) in map {
        if !out.contains_key(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

fn parse_string_obj(v: &Value, keys: &[&str], section: &str) -> Result<Obj, PatchFailure> {
    let map = as_obj_field(v, section)?;
    let mut out = Obj::new();
    for key in keys {
        if let Some(val) = map.get(*key) {
            let s = as_str_field(val, &format!("{section}.{key}"))?;
            out.insert((*key).to_owned(), Value::from(s));
        }
    }
    Ok(out)
}

fn parse_model_selection(v: &Value, path: &str) -> Result<Obj, PatchFailure> {
    let map = as_obj_field(v, path)?;
    let instance_id = trim(as_str_field(
        map.get("instanceId").ok_or_else(|| {
            bad_req(format!(
                "{path}.instanceId Invalid input: expected string, received undefined"
            ))
        })?,
        &format!("{path}.instanceId"),
    )?);
    if !(1..=200).contains(&utf16_len(instance_id)) {
        return Err(bad_req(format!(
            "{path}.instanceId must be 1 to 200 characters"
        )));
    }
    let model = trim(as_str_field(
        map.get("model").ok_or_else(|| {
            bad_req(format!(
                "{path}.model Invalid input: expected string, received undefined"
            ))
        })?,
        &format!("{path}.model"),
    )?);
    if !(1..=500).contains(&utf16_len(model)) {
        return Err(bad_req(format!("{path}.model must be 1 to 500 characters")));
    }
    let mut out = Obj::new();
    out.insert("instanceId".into(), Value::from(instance_id));
    out.insert("model".into(), Value::from(model));
    let mut has_effort = false;
    if let Some(effort_val) = map.get("effort") {
        let e = as_str_field(effort_val, &format!("{path}.effort"))?;
        if !EFFORT_LEVELS.contains(&e) {
            return Err(bad_enum(&format!("{path}.effort"), EFFORT_LEVELS));
        }
        out.insert("effort".into(), Value::from(e));
        has_effort = true;
    }
    if let Some(variant_val) = map.get("variant") {
        if !crate::routes::bot_settings::is_model_variant(variant_val) {
            return Err(bad_req(format!("{path}.variant invalid model variant")));
        }
        if has_effort {
            return Err(bad_req(format!(
                "{path} choose either a model variant or an effort level"
            )));
        }
        out.insert("variant".into(), variant_val.clone());
    }
    Ok(out)
}

fn check_strict_keys(map: &Obj, allowed: &[&str], section: &str) -> Result<(), PatchFailure> {
    for k in map.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(bad_req(format!("{section} Unrecognized key: \"{k}\"")));
        }
    }
    Ok(())
}

/// `parseConfigPatchForPerson(body)` (`server/config.ts:562-568`, `server/decider/config-errors.ts`).
pub fn parse_config_patch(body: &Value) -> Result<Obj, PatchFailure> {
    let Some(root) = body.as_object() else {
        return Err(bad_req(format!(
            "Invalid input: expected object, received {}",
            zod_received(body)
        )));
    };
    let mut patch = Obj::new();

    if let Some(v) = root.get("signIn") {
        let map = as_obj_field(v, "signIn")?;
        let mut out = Obj::new();
        for (key, max_items) in [("admins", 500usize), ("members", 5000usize)] {
            if let Some(arr_val) = map.get(key) {
                let arr = as_array_field(arr_val, &format!("signIn.{key}"))?;
                if arr.len() > max_items {
                    return Err(bad_req(format!("signIn.{key} too many items")));
                }
                let mut items = Vec::with_capacity(arr.len());
                for (idx, item) in arr.iter().enumerate() {
                    let s = as_str_field(item, &format!("signIn.{key}.{idx}"))?;
                    if utf16_len(s) > 320 {
                        return Err(bad_req(format!("signIn.{key}.{idx} entry too long")));
                    }
                    items.push(Value::from(s));
                }
                out.insert(key.into(), Value::Array(items));
            }
        }
        patch.insert("signIn".into(), Value::Object(out));
    }

    if let Some(v) = root.get("defaultModelSelection") {
        patch.insert(
            "defaultModelSelection".into(),
            Value::Object(parse_model_selection(v, "defaultModelSelection")?),
        );
    }

    if let Some(v) = root.get("automaticRecovery") {
        let map = as_obj_field(v, "automaticRecovery")?;
        check_strict_keys(map, &["enabled", "backup"], "automaticRecovery")?;
        let enabled = as_bool_field(
            map.get("enabled").ok_or_else(|| {
                bad_req(
                    "automaticRecovery.enabled Invalid input: expected boolean, received undefined",
                )
            })?,
            "automaticRecovery.enabled",
        )?;
        let mut out = Obj::new();
        out.insert("enabled".into(), Value::Bool(enabled));
        if let Some(backup_val) = map.get("backup") {
            out.insert(
                "backup".into(),
                Value::Object(parse_model_selection(
                    backup_val,
                    "automaticRecovery.backup",
                )?),
            );
        } else if enabled {
            return Err(bad_req(
                "automaticRecovery.backup Choose a backup model before enabling automatic recovery",
            ));
        }
        patch.insert("automaticRecovery".into(), Value::Object(out));
    }

    if let Some(v) = root.get("cacheKeepWarm") {
        let map = as_obj_field(v, "cacheKeepWarm")?;
        check_strict_keys(map, &["enabled", "windowMinutes"], "cacheKeepWarm")?;
        let enabled = as_bool_field(
            map.get("enabled").ok_or_else(|| {
                bad_req("cacheKeepWarm.enabled Invalid input: expected boolean, received undefined")
            })?,
            "cacheKeepWarm.enabled",
        )?;
        let mut out = Obj::new();
        out.insert("enabled".into(), Value::Bool(enabled));
        if let Some(w) = map.get("windowMinutes") {
            let mins = as_int_in(
                w,
                15,
                MAX_CACHE_KEEPWARM_WINDOW_MINUTES,
                "cacheKeepWarm.windowMinutes",
            )?;
            out.insert("windowMinutes".into(), Value::from(mins));
        }
        patch.insert("cacheKeepWarm".into(), Value::Object(out));
    }

    if let Some(v) = root.get("newBotDefaults") {
        // Basic structural validation; full newBotDefaults with routines/skills is complex, keep honest check.
        let map = as_obj_field(v, "newBotDefaults")?;
        let profile = match map.get("profile") {
            Some(pv) => as_obj_field(pv, "newBotDefaults.profile")?,
            None => {
                return Err(bad_req(
                    "newBotDefaults.profile Invalid input: expected object, received undefined",
                ));
            }
        };
        let mut out = map.clone();
        if let Some(ms) = profile.get("modelSelection") {
            let parsed_ms = parse_model_selection(ms, "newBotDefaults.profile.modelSelection")?;
            let mut next_prof = profile.clone();
            next_prof.insert("modelSelection".into(), Value::Object(parsed_ms));
            out.insert("profile".into(), Value::Object(next_prof));
        }
        if let Some(skills_val) = map.get("skills") {
            let skills = as_array_field(skills_val, "newBotDefaults.skills")?;
            for (idx, skill) in skills.iter().enumerate() {
                let s_obj = as_obj_field(skill, &format!("newBotDefaults.skills.{idx}"))?;
                let name = as_str_field(
                    s_obj.get("name").ok_or_else(|| {
                        bad_req(format!(
                            "newBotDefaults.skills.{idx}.name Invalid input: expected string, received undefined"
                        ))
                    })?,
                    &format!("newBotDefaults.skills.{idx}.name"),
                )?;
                let text = as_str_field(
                    s_obj.get("text").ok_or_else(|| {
                        bad_req(format!(
                            "newBotDefaults.skills.{idx}.text Invalid input: expected string, received undefined"
                        ))
                    })?,
                    &format!("newBotDefaults.skills.{idx}.text"),
                )?;
                match crate::skills::parse_skill_md(text) {
                    Ok(parsed) if parsed.name == name => {}
                    _ => return Err(bad_req("Skill name does not match its contents")),
                }
            }
        }
        patch.insert("newBotDefaults".into(), Value::Object(out));
    }

    if let Some(v) = root.get("newBots") {
        let map = as_obj_field(v, "newBots")?;
        check_strict_keys(map, &["effort"], "newBots")?;
        let mut out = Obj::new();
        if let Some(effort_val) = map.get("effort") {
            if effort_val.is_null() {
                out.insert("effort".into(), Value::Null);
            } else {
                let e = as_str_field(effort_val, "newBots.effort")?;
                if !EFFORT_LEVELS.contains(&e) {
                    return Err(bad_enum("newBots.effort", EFFORT_LEVELS));
                }
                out.insert("effort".into(), Value::from(e));
            }
        }
        patch.insert("newBots".into(), Value::Object(out));
    }

    for (section, keys) in [
        ("mistral", &["key"][..]),
        ("cerebras", &["key"]),
        ("treg", &["key"]),
        ("postiz", &["key", "url"]),
        ("groq", &["key", "url"]),
        ("greenference", &["key"]),
        ("modelgo", &["key"]),
        ("meta", &["key", "url"]),
        ("deepseek", &["key"]),
        ("xai", &["key", "url"]),
        ("openai", &["key"]),
        ("openrouter", &["key"]),
        ("openaiCompat", &["key", "url", "model", "provider"]),
        ("composio", &["apiKey", "userId", "sessionId"]),
        ("box", &["token"]),
    ] {
        if let Some(v) = root.get(section) {
            patch.insert(
                section.into(),
                Value::Object(parse_string_obj(v, keys, section)?),
            );
        }
    }

    if let Some(v) = root.get("anthropic") {
        let map = as_obj_field(v, "anthropic")?;
        let mut out = Obj::new();
        for key in ["key", "url"] {
            if let Some(val) = map.get(key) {
                out.insert(
                    key.into(),
                    Value::from(as_str_field(val, &format!("anthropic.{key}"))?),
                );
            }
        }
        if let Some(val) = map.get("everyClaudeBot") {
            out.insert(
                "everyClaudeBot".into(),
                Value::Bool(as_bool_field(val, "anthropic.everyClaudeBot")?),
            );
        }
        patch.insert("anthropic".into(), Value::Object(out));
    }

    if let Some(v) = root.get("budgets") {
        let map = as_obj_field(v, "budgets")?;
        let mut out = Obj::new();
        if let Some(m) = map.get("monthlyUsd") {
            let n = as_num_in(m, 0.0, 1_000_000.0, "budgets.monthlyUsd")?;
            out.insert("monthlyUsd".into(), crate::js_text::number_value(n));
        }
        if let Some(w) = map.get("warnAtPercent") {
            let n = as_int_in(w, 1, 100, "budgets.warnAtPercent")?;
            out.insert("warnAtPercent".into(), Value::from(n));
        }
        patch.insert("budgets".into(), Value::Object(out));
    }

    if let Some(v) = root.get("usageCaps") {
        let _ = as_obj_field(v, "usageCaps")?;
        // Reuse K007's exact zod parser (`crate::usage_caps_config::parse_usage_caps`).
        let raw_json = serde_json::to_string(v).map_err(|_| bad_req("usageCaps invalid"))?;
        let js_val = crate::memory_upkeep::json::parse(&raw_json)
            .ok_or_else(|| bad_req("usageCaps invalid"))?;
        match parse_usage_caps(&js_val) {
            Ok(caps) => {
                patch.insert("usageCaps".into(), caps.to_value());
            }
            Err(issues) => {
                let first = issues.first();
                let msg = match first {
                    Some(issue) if issue.path.is_empty() => format!("usageCaps {}", issue.message),
                    Some(issue) => format!("usageCaps.{} {}", issue.path.join("."), issue.message),
                    None => "Invalid configuration".to_owned(),
                };
                return Err(bad_req(msg));
            }
        }
    }

    if let Some(v) = root.get("billing") {
        let map = as_obj_field(v, "billing")?;
        let mut out = Obj::new();
        if let Some(cur) = map.get("currency") {
            let s = as_str_field(cur, "billing.currency")?;
            if s.len() != 3 || !s.bytes().all(|b| b.is_ascii_uppercase()) {
                return Err(bad_req(
                    "billing.currency Invalid string: must match pattern /^[A-Z]{3}$/",
                ));
            }
            out.insert("currency".into(), Value::from(s));
        }
        if let Some(prices_val) = map.get("prices") {
            let prices = as_record_field(prices_val, "billing.prices")?;
            let mut p_out = Obj::new();
            for (k, entry) in prices {
                if !(1..=160).contains(&utf16_len(k)) {
                    return Err(bad_req("billing.prices key length invalid"));
                }
                let em = as_obj_field(entry, &format!("billing.prices.{k}"))?;
                let inp = as_num_in(
                    em.get("inputPerMillion").ok_or_else(|| {
                        bad_req(format!(
                            "billing.prices.{k}.inputPerMillion Invalid input: expected number, received undefined"
                        ))
                    })?,
                    0.0,
                    1_000_000.0,
                    &format!("billing.prices.{k}.inputPerMillion"),
                )?;
                let outp = as_num_in(
                    em.get("outputPerMillion").ok_or_else(|| {
                        bad_req(format!(
                            "billing.prices.{k}.outputPerMillion Invalid input: expected number, received undefined"
                        ))
                    })?,
                    0.0,
                    1_000_000.0,
                    &format!("billing.prices.{k}.outputPerMillion"),
                )?;
                let mut e_out = Obj::new();
                e_out.insert("inputPerMillion".into(), crate::js_text::number_value(inp));
                e_out.insert(
                    "outputPerMillion".into(),
                    crate::js_text::number_value(outp),
                );
                if let Some(c) = em.get("cachedInputPerMillion") {
                    let cn = as_num_in(
                        c,
                        0.0,
                        1_000_000.0,
                        &format!("billing.prices.{k}.cachedInputPerMillion"),
                    )?;
                    e_out.insert(
                        "cachedInputPerMillion".into(),
                        crate::js_text::number_value(cn),
                    );
                }
                p_out.insert(k.clone(), Value::Object(e_out));
            }
            out.insert("prices".into(), Value::Object(p_out));
        }
        patch.insert("billing".into(), Value::Object(out));
    }

    if let Some(v) = root.get("vps") {
        let map = as_obj_field(v, "vps")?;
        let mut out = Obj::new();
        if let Some(alias_val) = map.get("sshAlias") {
            let s = as_str_field(alias_val, "vps.sshAlias")?;
            if !s.is_empty() && !is_valid_ssh_alias(s) {
                return Err(bad_req("vps.sshAlias must be a simple SSH config alias"));
            }
            out.insert("sshAlias".into(), Value::from(s));
        }
        patch.insert("vps".into(), Value::Object(out));
    }

    if let Some(v) = root.get("vpsServers") {
        let arr = as_array_field(v, "vpsServers")?;
        if arr.len() > 20 {
            return Err(bad_req("vpsServers too many servers"));
        }
        let mut out = Vec::with_capacity(arr.len());
        let mut seen = HashSet::new();
        for (idx, item) in arr.iter().enumerate() {
            let m = as_obj_field(item, &format!("vpsServers.{idx}"))?;
            let name = trim(as_str_field(
                m.get("name").ok_or_else(|| {
                    bad_req(format!(
                        "vpsServers.{idx}.name Invalid input: expected string, received undefined"
                    ))
                })?,
                &format!("vpsServers.{idx}.name"),
            )?);
            if !(1..=60).contains(&utf16_len(name)) {
                return Err(bad_req(format!("vpsServers.{idx}.name length invalid")));
            }
            if name.chars().any(|c| {
                c.is_control()
                    || matches!(
                        c,
                        '\u{200b}'..='\u{200f}'
                            | '\u{2028}'..='\u{202f}'
                            | '\u{2060}'..='\u{206f}'
                            | '\u{feff}'
                    )
            }) {
                return Err(bad_req(format!("vpsServers.{idx}.name must be plain text")));
            }
            let alias = as_str_field(
                m.get("sshAlias").ok_or_else(|| {
                    bad_req(format!(
                        "vpsServers.{idx}.sshAlias Invalid input: expected string, received undefined"
                    ))
                })?,
                &format!("vpsServers.{idx}.sshAlias"),
            )?;
            if !is_valid_ssh_alias(alias) {
                return Err(bad_req(format!(
                    "vpsServers.{idx}.sshAlias must be a simple SSH config alias"
                )));
            }
            if !seen.insert(alias.to_owned()) {
                return Err(bad_req("vpsServers each server needs its own SSH alias"));
            }
            out.push(json!({ "name": name, "sshAlias": alias }));
        }
        patch.insert("vpsServers".into(), Value::Array(out));
    }

    if let Some(v) = root.get("opencodeGo") {
        let map = as_obj_field(v, "opencodeGo")?;
        let mut out = Obj::new();
        if let Some(ak) = map.get("apiKey") {
            out.insert(
                "apiKey".into(),
                Value::from(as_str_field(ak, "opencodeGo.apiKey")?),
            );
        }
        if let Some(pk) = map.get("providerKeys") {
            let pkm = as_record_field(pk, "opencodeGo.providerKeys")?;
            let mut next_pk = Obj::new();
            for (k, val) in pkm {
                next_pk.insert(
                    k.clone(),
                    Value::from(as_str_field(val, &format!("opencodeGo.providerKeys.{k}"))?),
                );
            }
            out.insert("providerKeys".into(), Value::Object(next_pk));
        }
        patch.insert("opencodeGo".into(), Value::Object(out));
    }

    if let Some(v) = root.get("tts") {
        let map = as_obj_field(v, "tts")?;
        let mut out = Obj::new();
        for key in ["key", "fishKey", "geminiKey", "voice"] {
            if let Some(val) = map.get(key) {
                out.insert(
                    key.into(),
                    Value::from(as_str_field(val, &format!("tts.{key}"))?),
                );
            }
        }
        if let Some(prov) = map.get("provider") {
            let p = as_str_field(prov, "tts.provider")?;
            if !matches!(
                p,
                "elevenlabs"
                    | "fish"
                    | "system"
                    | "chatterbox"
                    | "xai"
                    | "gemini"
                    | "openai"
                    | "deepseek"
            ) {
                return Err(bad_enum(
                    "tts.provider",
                    &[
                        "elevenlabs",
                        "fish",
                        "system",
                        "chatterbox",
                        "xai",
                        "gemini",
                        "openai",
                        "deepseek",
                    ],
                ));
            }
            out.insert("provider".into(), Value::from(p));
        }
        if let Some(base_url) = map.get("baseUrl") {
            let u = trim(as_str_field(base_url, "tts.baseUrl")?);
            if utf16_len(u) > 2048 {
                return Err(bad_req("tts.baseUrl too long"));
            }
            if !u.is_empty()
                && !u
                    .get(..7)
                    .is_some_and(|h| h.eq_ignore_ascii_case("http://"))
                && !u
                    .get(..8)
                    .is_some_and(|h| h.eq_ignore_ascii_case("https://"))
            {
                return Err(bad_req(
                    "tts.baseUrl the Chatterbox server address must start with http:// or https://",
                ));
            }
            out.insert("baseUrl".into(), Value::from(u));
        }
        if let Some(val) = map.get("model") {
            out.insert("model".into(), Value::from(as_str_field(val, "tts.model")?));
        }
        if let Some(hw) = map.get("hearWith") {
            let s = as_str_field(hw, "tts.hearWith")?;
            if !matches!(s, "device" | "elevenlabs") {
                return Err(bad_enum("tts.hearWith", &["device", "elevenlabs"]));
            }
            out.insert("hearWith".into(), Value::from(s));
        }
        if let Some(hl) = map.get("hearLanguage") {
            let raw = as_str_field(hl, "tts.hearLanguage")?;
            let lower = trim(raw).to_ascii_lowercase();
            let valid = (raw.is_empty() && lower.is_empty())
                || ((2..=3).contains(&lower.len())
                    && lower.bytes().all(|b| b.is_ascii_lowercase()));
            if !valid {
                return Err(bad_req("tts.hearLanguage invalid language code"));
            }
            out.insert("hearLanguage".into(), Value::from(lower));
        }
        if let Some(fm) = map.get("fishModel") {
            let s = as_str_field(fm, "tts.fishModel")?;
            if !matches!(s, "s2.1-pro" | "s2.1-pro-free") {
                return Err(bad_enum("tts.fishModel", &["s2.1-pro", "s2.1-pro-free"]));
            }
            out.insert("fishModel".into(), Value::from(s));
        }
        if let Some(er) = map.get("everyReply") {
            out.insert(
                "everyReply".into(),
                Value::Bool(as_bool_field(er, "tts.everyReply")?),
            );
        }
        patch.insert("tts".into(), Value::Object(out));
    }

    if let Some(v) = root.get("decider") {
        let map = as_obj_field(v, "decider")?;
        let mut out = Obj::new();
        if let Some(en) = map.get("enabled") {
            out.insert(
                "enabled".into(),
                Value::Bool(as_bool_field(en, "decider.enabled")?),
            );
        }
        if let Some(prov) = map.get("provider") {
            let p = as_str_field(prov, "decider.provider")?;
            if !matches!(p, "jev" | "openrouter" | "custom" | "off") {
                return Err(bad_enum(
                    "decider.provider",
                    &["jev", "openrouter", "custom", "off"],
                ));
            }
            out.insert("provider".into(), Value::from(p));
        }
        for key in ["key", "openrouterKey", "customKey", "workersAiToken"] {
            if let Some(val) = map.get(key) {
                out.insert(
                    key.into(),
                    Value::from(as_str_field(val, &format!("decider.{key}"))?),
                );
            }
        }
        for (key, err_msg) in [
            (
                "customBaseUrl",
                "decider.customBaseUrl the custom endpoint address must start with http:// or https://",
            ),
            (
                "workersAiBaseUrl",
                "decider.workersAiBaseUrl the Workers AI address must start with http:// or https://",
            ),
            (
                "baseUrl",
                "decider.baseUrl the decision model address must start with http:// or https://",
            ),
            (
                "openrouterBaseUrl",
                "decider.openrouterBaseUrl the OpenRouter address must start with http:// or https://",
            ),
        ] {
            if let Some(val) = map.get(key) {
                let u = trim(as_str_field(val, &format!("decider.{key}"))?);
                if utf16_len(u) > 2048 {
                    return Err(bad_req(format!("decider.{key} too long")));
                }
                if !u.is_empty()
                    && !u
                        .get(..7)
                        .is_some_and(|h| h.eq_ignore_ascii_case("http://"))
                    && !u
                        .get(..8)
                        .is_some_and(|h| h.eq_ignore_ascii_case("https://"))
                {
                    return Err(bad_req(err_msg));
                }
                out.insert(key.into(), Value::from(u));
            }
        }
        if let Some(cm) = map.get("customModel") {
            let s = trim(as_str_field(cm, "decider.customModel")?);
            if utf16_len(s) > 128 {
                return Err(bad_req("decider.customModel too long"));
            }
            out.insert("customModel".into(), Value::from(s));
        }
        if let Some(ca) = map.get("customApi") {
            let s = as_str_field(ca, "decider.customApi")?;
            if !matches!(s, "systemone" | "decisions" | "chat") {
                return Err(bad_enum(
                    "decider.customApi",
                    &["systemone", "decisions", "chat"],
                ));
            }
            out.insert("customApi".into(), Value::from(s));
        }
        if let Some(acc) = map.get("workersAiAccountId") {
            let s = trim(as_str_field(acc, "decider.workersAiAccountId")?);
            if !s.is_empty() && !is_workers_ai_account_id(s) {
                return Err(PatchFailure::Http {
                    status: 400,
                    body: json!({
                        "error": "decider.workersAiAccountId a Cloudflare account ID is 32 letters and digits",
                        "errorKey": "serverError.decider.accountFormat",
                    }),
                });
            }
            out.insert("workersAiAccountId".into(), Value::from(s));
        }
        if let Some(om) = map.get("openrouterModel") {
            let s = trim(as_str_field(om, "decider.openrouterModel")?);
            let valid = utf16_len(s) <= 128 && is_openrouter_model_id(s);
            if !valid {
                return Err(bad_req(
                    "decider.openrouterModel an OpenRouter model id looks like vendor/model",
                ));
            }
            out.insert("openrouterModel".into(), Value::from(s));
        }
        if let Some(oa) = map.get("openrouterApi") {
            let s = as_str_field(oa, "decider.openrouterApi")?;
            if !matches!(s, "chat" | "decisions") {
                return Err(bad_enum("decider.openrouterApi", &["chat", "decisions"]));
            }
            out.insert("openrouterApi".into(), Value::from(s));
        }
        if let Some(jobs) = map.get("jobs") {
            let jm = as_obj_field(jobs, "decider.jobs")?;
            let mut j_out = Obj::new();
            for jk in ["roomRouting", "inboxTriage"] {
                if let Some(jv) = jm.get(jk) {
                    j_out.insert(
                        jk.into(),
                        Value::Bool(as_bool_field(jv, &format!("decider.jobs.{jk}"))?),
                    );
                }
            }
            out.insert("jobs".into(), Value::Object(j_out));
        }
        patch.insert("decider".into(), Value::Object(out));
    }

    if let Some(v) = root.get("live") {
        let _ = as_obj_field(v, "live")?;
        let parsed = parse_live(Some(v)).ok_or_else(|| bad_req("live invalid configuration"))?;
        patch.insert("live".into(), Value::Object(parsed));
    }

    if let Some(v) = root.get("imageGen") {
        patch.insert("imageGen".into(), Value::Object(parse_image_gen_patch(v)?));
    }

    if let Some(v) = root.get("everyBotRules") {
        let s = as_str_field(v, "everyBotRules")?;
        if utf16_len(s) > 24_000 {
            return Err(bad_req("everyBotRules too long"));
        }
        patch.insert("everyBotRules".into(), Value::from(s));
    }

    if let Some(v) = root.get("profile") {
        let map = as_obj_field(v, "profile")?;
        let mut out = Obj::new();
        for key in ["name", "email"] {
            if let Some(val) = map.get(key) {
                out.insert(
                    key.into(),
                    Value::from(as_str_field(val, &format!("profile.{key}"))?),
                );
            }
        }
        if let Some(val) = map.get("aboutMe") {
            let s = as_str_field(val, "profile.aboutMe")?;
            if utf16_len(s) > 24_000 {
                return Err(bad_req("profile.aboutMe too long"));
            }
            out.insert("aboutMe".into(), Value::from(s));
        }
        if let Some(val) = map.get("avatarUrl") {
            match val {
                Value::String(s) => {
                    if !s.is_empty() && !crate::profile::is_valid_bot_avatar_url(s) {
                        return Err(bad_req(
                            "profile.avatarUrl must be a stored PNG, JPEG, GIF, or WebP attachment",
                        ));
                    }
                    out.insert("avatarUrl".into(), Value::from(s.as_str()));
                }
                _ => return Err(bad_req("profile.avatarUrl Invalid input")),
            }
        }
        patch.insert("profile".into(), Value::Object(out));
    }

    if let Some(v) = root.get("language") {
        let s = as_str_field(v, "language")?;
        patch.insert("language".into(), Value::from(s));
    }

    if let Some(v) = root.get("computerName") {
        let s = trim(as_str_field(v, "computerName")?);
        if utf16_len(s) > 63 {
            return Err(bad_req("computerName too long"));
        }
        patch.insert("computerName".into(), Value::from(s));
    }

    if let Some(v) = root.get("rooms") {
        let map = as_obj_field(v, "rooms")?;
        let mins = as_int_in(
            map.get("turnTimeoutMinutes").ok_or_else(|| {
                bad_req(
                    "rooms.turnTimeoutMinutes Invalid input: expected number, received undefined",
                )
            })?,
            1,
            1_440,
            "rooms.turnTimeoutMinutes",
        )?;
        patch.insert("rooms".into(), json!({ "turnTimeoutMinutes": mins }));
    }

    if let Some(v) = root.get("mcp") {
        let map = as_obj_field(v, "mcp")?;
        check_strict_keys(map, &["callTimeoutMinutes"], "mcp")?;
        let mut out = Obj::new();
        if let Some(val) = map.get("callTimeoutMinutes") {
            let mins = as_int_in(val, 1, 60, "mcp.callTimeoutMinutes")?;
            out.insert("callTimeoutMinutes".into(), Value::from(mins));
        }
        patch.insert("mcp".into(), Value::Object(out));
    }

    if let Some(v) = root.get("context") {
        let map = as_obj_field(v, "context")?;
        let mut out = Obj::new();
        if let Some(val) = map.get("compactAt") {
            let n = as_num_in(val, f64::MIN_POSITIVE, 10_000_000.0, "context.compactAt")?;
            out.insert("compactAt".into(), crate::js_text::number_value(n));
        }
        if let Some(val) = map.get("autoCompact") {
            out.insert(
                "autoCompact".into(),
                Value::Bool(as_bool_field(val, "context.autoCompact")?),
            );
        }
        if let Some(val) = map.get("roomCompactAt") {
            let n = as_num_in(
                val,
                f64::MIN_POSITIVE,
                10_000_000.0,
                "context.roomCompactAt",
            )?;
            out.insert("roomCompactAt".into(), crate::js_text::number_value(n));
        }
        if let Some(val) = map.get("roomSessions") {
            out.insert(
                "roomSessions".into(),
                Value::Bool(as_bool_field(val, "context.roomSessions")?),
            );
        }
        if let Some(val) = map.get("rebuildBytes") {
            let n = as_int_in(val, 1_024, 1_000_000, "context.rebuildBytes")?;
            out.insert("rebuildBytes".into(), Value::from(n));
        }
        if let Some(val) = map.get("replayToolHistory") {
            out.insert(
                "replayToolHistory".into(),
                Value::Bool(as_bool_field(val, "context.replayToolHistory")?),
            );
        }
        patch.insert("context".into(), Value::Object(out));
    }

    if let Some(v) = root.get("memory") {
        let map = as_obj_field(v, "memory")?;
        check_strict_keys(map, &["captureQuietMs", "tidyHour"], "memory")?;
        let mut out = Obj::new();
        if let Some(val) = map.get("captureQuietMs") {
            let ms = as_int_in(val, 1_000, 24 * 60 * 60_000, "memory.captureQuietMs")?;
            out.insert("captureQuietMs".into(), Value::from(ms));
        }
        if let Some(val) = map.get("tidyHour") {
            let h = as_int_in(val, 0, 23, "memory.tidyHour")?;
            out.insert("tidyHour".into(), Value::from(h));
        }
        patch.insert("memory".into(), Value::Object(out));
    }

    if let Some(v) = root.get("threads") {
        let map = as_obj_field(v, "threads")?;
        check_strict_keys(
            map,
            &[
                "maxConcurrentPerBot",
                "eventLogMaxBytes",
                "eventLogRetentionDays",
            ],
            "threads",
        )?;
        let mut out = Obj::new();
        if let Some(val) = map.get("maxConcurrentPerBot") {
            let n = as_int_in(
                val,
                1,
                MAX_CONCURRENT_BOT_THREADS,
                "threads.maxConcurrentPerBot",
            )?;
            out.insert("maxConcurrentPerBot".into(), Value::from(n));
        }
        if let Some(val) = map.get("eventLogMaxBytes") {
            if val.is_null() {
                out.insert("eventLogMaxBytes".into(), Value::Null);
            } else {
                let n = as_int_in(
                    val,
                    MIN_THREAD_EVENT_LOG_BYTES,
                    MAX_THREAD_EVENT_LOG_BYTES,
                    "threads.eventLogMaxBytes",
                )?;
                out.insert("eventLogMaxBytes".into(), Value::from(n));
            }
        }
        if let Some(val) = map.get("eventLogRetentionDays") {
            if val.is_null() {
                out.insert("eventLogRetentionDays".into(), Value::Null);
            } else {
                let n = as_int_in(val, 1, 3650, "threads.eventLogRetentionDays")?;
                out.insert("eventLogRetentionDays".into(), Value::from(n));
            }
        }
        patch.insert("threads".into(), Value::Object(out));
    }

    if let Some(v) = root.get("burst") {
        let map = as_obj_field(v, "burst")?;
        check_strict_keys(map, &["maxParallel"], "burst")?;
        let mut out = Obj::new();
        if let Some(val) = map.get("maxParallel") {
            let n = as_int_in(val, 1, 100, "burst.maxParallel")?;
            out.insert("maxParallel".into(), Value::from(n));
        }
        patch.insert("burst".into(), Value::Object(out));
    }

    if let Some(v) = root.get("decisions") {
        let map = as_obj_field(v, "decisions")?;
        check_strict_keys(map, &["retentionDays"], "decisions")?;
        let mut out = Obj::new();
        if let Some(val) = map.get("retentionDays") {
            let n = as_int_in(
                val,
                1,
                MAX_DECISION_RETENTION_DAYS,
                "decisions.retentionDays",
            )?;
            out.insert("retentionDays".into(), Value::from(n));
        }
        patch.insert("decisions".into(), Value::Object(out));
    }

    if let Some(v) = root.get("loopGuard") {
        let map = as_obj_field(v, "loopGuard")?;
        check_strict_keys(
            map,
            &[
                "enabled",
                "steerAt",
                "stopAt",
                "unattended",
                "unattendedStopAt",
                "correctiveRounds",
            ],
            "loopGuard",
        )?;
        let mut out = Obj::new();
        if let Some(val) = map.get("enabled") {
            out.insert(
                "enabled".into(),
                Value::Bool(as_bool_field(val, "loopGuard.enabled")?),
            );
        }
        if let Some(val) = map.get("steerAt") {
            out.insert(
                "steerAt".into(),
                Value::from(as_int_in(val, 2, 50, "loopGuard.steerAt")?),
            );
        }
        if let Some(val) = map.get("stopAt") {
            if val.is_null() {
                out.insert("stopAt".into(), Value::Null);
            } else {
                out.insert(
                    "stopAt".into(),
                    Value::from(as_int_in(val, 2, 50, "loopGuard.stopAt")?),
                );
            }
        }
        if let Some(val) = map.get("unattended") {
            out.insert(
                "unattended".into(),
                Value::Bool(as_bool_field(val, "loopGuard.unattended")?),
            );
        }
        if let Some(val) = map.get("unattendedStopAt") {
            out.insert(
                "unattendedStopAt".into(),
                Value::from(as_int_in(val, 2, 50, "loopGuard.unattendedStopAt")?),
            );
        }
        if let Some(val) = map.get("correctiveRounds") {
            out.insert(
                "correctiveRounds".into(),
                Value::from(as_int_in(val, 0, 5, "loopGuard.correctiveRounds")?),
            );
        }
        patch.insert("loopGuard".into(), Value::Object(out));
    }

    if let Some(v) = root.get("safetyFloor") {
        let map = as_obj_field(v, "safetyFloor")?;
        check_strict_keys(map, &["enabled"], "safetyFloor")?;
        let mut out = Obj::new();
        if let Some(val) = map.get("enabled") {
            out.insert(
                "enabled".into(),
                Value::Bool(as_bool_field(val, "safetyFloor.enabled")?),
            );
        }
        patch.insert("safetyFloor".into(), Value::Object(out));
    }

    if let Some(v) = root.get("localVm") {
        let map = as_obj_field(v, "localVm")?;
        let mut out = Obj::new();
        if let Some(val) = map.get("mode") {
            let m = as_str_field(val, "localVm.mode")?;
            if !matches!(m, "shared" | "per-bot" | "pool") {
                return Err(bad_enum("localVm.mode", &["shared", "per-bot", "pool"]));
            }
            out.insert("mode".into(), Value::from(m));
        }
        if let Some(val) = map.get("maxInstances") {
            out.insert(
                "maxInstances".into(),
                Value::from(as_int_in(val, 1, 8, "localVm.maxInstances")?),
            );
        }
        if let Some(val) = map.get("idleTimeoutMinutes") {
            out.insert(
                "idleTimeoutMinutes".into(),
                Value::from(as_int_in(val, 5, 1_440, "localVm.idleTimeoutMinutes")?),
            );
        }
        if let Some(val) = map.get("preserveInstalledApps") {
            out.insert(
                "preserveInstalledApps".into(),
                Value::Bool(as_bool_field(val, "localVm.preserveInstalledApps")?),
            );
        }
        if let Some(val) = map.get("memoryGb") {
            out.insert(
                "memoryGb".into(),
                Value::from(as_int_in(val, 2, 128, "localVm.memoryGb")?),
            );
        }
        if let Some(val) = map.get("cpus") {
            out.insert(
                "cpus".into(),
                Value::from(as_int_in(val, 1, 64, "localVm.cpus")?),
            );
        }
        patch.insert("localVm".into(), Value::Object(out));
    }

    if let Some(v) = root.get("features") {
        let map = as_obj_field(v, "features")?;
        let mut out = Obj::new();
        for key in ["skillAuthoring", "skillReview"] {
            if let Some(val) = map.get(key) {
                out.insert(
                    key.into(),
                    Value::Bool(as_bool_field(val, &format!("features.{key}"))?),
                );
            }
        }
        if let Some(val) = map.get("skillReviewSteps") {
            out.insert(
                "skillReviewSteps".into(),
                Value::from(as_int_in(
                    val,
                    MIN_SKILL_REVIEW_STEPS,
                    MAX_SKILL_REVIEW_STEPS,
                    "features.skillReviewSteps",
                )?),
            );
        }
        for key in [
            "showToolCalls",
            "browser",
            "sharedComputers",
            "claudeUserMcp",
            "claudeUserSkills",
            "llmThreadTitles",
            "smartSetupChoices",
            "autoRecall",
            "skillsLibrary",
        ] {
            if let Some(val) = map.get(key) {
                out.insert(
                    key.into(),
                    Value::Bool(as_bool_field(val, &format!("features.{key}"))?),
                );
            }
        }
        if let Some(val) = map.get("shareLearnedSkills") {
            let s = as_str_field(val, "features.shareLearnedSkills")?;
            if !matches!(s, "off" | "ask" | "auto") {
                return Err(bad_enum(
                    "features.shareLearnedSkills",
                    &["off", "ask", "auto"],
                ));
            }
            out.insert("shareLearnedSkills".into(), Value::from(s));
        }
        for key in [
            "roomMemoryCapture",
            "parallelRoomJobs",
            "acpPlanLines",
            "agentsToolBridge",
            "savedSteps",
            "usbPhoneTakeover",
            "cloudComputerAutoReplace",
            "phonePush",
        ] {
            if let Some(val) = map.get(key) {
                out.insert(
                    key.into(),
                    Value::Bool(as_bool_field(val, &format!("features.{key}"))?),
                );
            }
        }
        patch.insert("features".into(), Value::Object(out));
    }

    if let Some(v) = root.get("onboarding") {
        let map = as_obj_field(v, "onboarding")?;
        check_strict_keys(
            map,
            &[
                "completedAt",
                "version",
                "reelSeen",
                "hintsSeen",
                "firstTurnAt",
            ],
            "onboarding",
        )?;
        let mut out = Obj::new();
        if let Some(val) = map.get("completedAt") {
            let s = trim(as_str_field(val, "onboarding.completedAt")?);
            if utf16_len(s) > 40 {
                return Err(bad_req("onboarding.completedAt too long"));
            }
            out.insert("completedAt".into(), Value::from(s));
        }
        if let Some(val) = map.get("version") {
            out.insert(
                "version".into(),
                Value::from(as_int_in(val, 0, 1000, "onboarding.version")?),
            );
        }
        if let Some(val) = map.get("reelSeen") {
            out.insert(
                "reelSeen".into(),
                Value::Bool(as_bool_field(val, "onboarding.reelSeen")?),
            );
        }
        if let Some(val) = map.get("hintsSeen") {
            let arr = as_array_field(val, "onboarding.hintsSeen")?;
            if arr.len() > 100 {
                return Err(bad_req("onboarding.hintsSeen too many entries"));
            }
            let mut items = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                let s = trim(as_str_field(item, &format!("onboarding.hintsSeen.{idx}"))?);
                let len = utf16_len(s);
                if !(1..=60).contains(&len) {
                    return Err(bad_req("onboarding.hintsSeen entry length invalid"));
                }
                items.push(Value::from(s));
            }
            out.insert("hintsSeen".into(), Value::Array(items));
        }
        if let Some(val) = map.get("firstTurnAt") {
            let s = trim(as_str_field(val, "onboarding.firstTurnAt")?);
            if utf16_len(s) > 40 {
                return Err(bad_req("onboarding.firstTurnAt too long"));
            }
            out.insert("firstTurnAt".into(), Value::from(s));
        }
        patch.insert("onboarding".into(), Value::Object(out));
    }

    if let Some(v) = root.get("browserEngine") {
        let map = as_obj_field(v, "browserEngine")?;
        let mut out = Obj::new();
        if let Some(val) = map.get("attachCdpUrl") {
            let s = trim(as_str_field(val, "browserEngine.attachCdpUrl")?);
            if utf16_len(s) > 2048 || (!s.is_empty() && !is_valid_cdp_target(s)) {
                return Err(bad_req(
                    "browserEngine.attachCdpUrl must be a CDP port (1-65535) or an http(s)/ws(s) URL",
                ));
            }
            out.insert("attachCdpUrl".into(), Value::from(s));
        }
        if let Some(val) = map.get("idleTimeoutMinutes") {
            out.insert(
                "idleTimeoutMinutes".into(),
                Value::from(as_int_in(val, 1, 60, "browserEngine.idleTimeoutMinutes")?),
            );
        }
        if let Some(val) = map.get("egress") {
            let em = as_obj_field(val, "browserEngine.egress")?;
            let mut e_out = Obj::new();
            if let Some(pv) = em.get("proxy") {
                let s = trim(as_str_field(pv, "browserEngine.egress.proxy")?);
                if utf16_len(s) > 512 || (!s.is_empty() && parse_socks5_proxy(s).is_none()) {
                    return Err(bad_req(
                        "browserEngine.egress.proxy must be an unauthenticated socks5://host:port URL",
                    ));
                }
                e_out.insert("proxy".into(), Value::from(s));
            }
            if let Some(av) = em.get("allow") {
                let arr = as_array_field(av, "browserEngine.egress.allow")?;
                if arr.len() > 64 {
                    return Err(bad_req("browserEngine.egress.allow too many entries"));
                }
                let mut items = Vec::with_capacity(arr.len());
                for (idx, item) in arr.iter().enumerate() {
                    let s = trim(as_str_field(
                        item,
                        &format!("browserEngine.egress.allow.{idx}"),
                    )?);
                    if parse_allow_entry(s).is_none() {
                        return Err(bad_req(
                            "browserEngine.egress.allow must be an IP address or CIDR range, with an optional :port",
                        ));
                    }
                    items.push(Value::from(s));
                }
                e_out.insert("allow".into(), Value::Array(items));
            }
            if let Some(lv) = em.get("localNetwork") {
                e_out.insert(
                    "localNetwork".into(),
                    Value::Bool(as_bool_field(lv, "browserEngine.egress.localNetwork")?),
                );
            }
            out.insert("egress".into(), Value::Object(e_out));
        }
        if let Some(val) = map.get("engine") {
            let s = as_str_field(val, "browserEngine.engine")?;
            if !matches!(s, "agent-browser" | "chrome") {
                return Err(bad_enum(
                    "browserEngine.engine",
                    &["agent-browser", "chrome"],
                ));
            }
            out.insert("engine".into(), Value::from(s));
        }
        if let Some(val) = map.get("surface") {
            let s = as_str_field(val, "browserEngine.surface")?;
            if !matches!(s, "stream" | "pane") {
                return Err(bad_enum("browserEngine.surface", &["stream", "pane"]));
            }
            out.insert("surface".into(), Value::from(s));
        }
        if let Some(val) = map.get("cloudDisplay") {
            out.insert(
                "cloudDisplay".into(),
                Value::Bool(as_bool_field(val, "browserEngine.cloudDisplay")?),
            );
        }
        if let Some(val) = map.get("paneIdentity") {
            let s = as_str_field(val, "browserEngine.paneIdentity")?;
            if !matches!(s, "native" | "cleaned") {
                return Err(bad_enum(
                    "browserEngine.paneIdentity",
                    &["native", "cleaned"],
                ));
            }
            out.insert("paneIdentity".into(), Value::from(s));
        }
        patch.insert("browserEngine".into(), Value::Object(out));
    }

    if let Some(v) = root.get("browserProfiles") {
        let arr = as_array_field(v, "browserProfiles")?;
        if arr.len() > 20 {
            return Err(bad_req("browserProfiles too many profiles"));
        }
        let mut out = Vec::with_capacity(arr.len());
        let mut seen = HashSet::new();
        for (idx, item) in arr.iter().enumerate() {
            let m = as_obj_field(item, &format!("browserProfiles.{idx}"))?;
            check_strict_keys(
                m,
                &["id", "name", "browser"],
                &format!("browserProfiles.{idx}"),
            )?;
            let id = as_str_field(
                m.get("id").ok_or_else(|| {
                    bad_req(format!(
                        "browserProfiles.{idx}.id Invalid input: expected string, received undefined"
                    ))
                })?,
                &format!("browserProfiles.{idx}.id"),
            )?;
            let id_valid = (1..=40).contains(&id.len())
                && id.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'
                });
            if !id_valid {
                return Err(bad_req(format!("browserProfiles.{idx}.id invalid format")));
            }
            if id == "guest" {
                return Err(bad_req(format!(
                    "browserProfiles.{idx}.id guest is reserved"
                )));
            }
            let name = trim(as_str_field(
                m.get("name").ok_or_else(|| {
                    bad_req(format!(
                        "browserProfiles.{idx}.name Invalid input: expected string, received undefined"
                    ))
                })?,
                &format!("browserProfiles.{idx}.name"),
            )?);
            if !(1..=40).contains(&utf16_len(name)) {
                return Err(bad_req(format!(
                    "browserProfiles.{idx}.name length invalid"
                )));
            }
            if !seen.insert(id.to_owned()) {
                return Err(bad_req(format!(
                    "browserProfiles.{idx}.id browser profile id {id} is duplicated"
                )));
            }
            let mut p_out = Obj::new();
            p_out.insert("id".into(), Value::from(id));
            p_out.insert("name".into(), Value::from(name));
            if let Some(bv) = m.get("browser") {
                let b = as_str_field(bv, &format!("browserProfiles.{idx}.browser"))?;
                if b != "chrome" {
                    return Err(bad_enum(
                        &format!("browserProfiles.{idx}.browser"),
                        &["chrome"],
                    ));
                }
                p_out.insert("browser".into(), Value::from("chrome"));
            }
            out.push(Value::Object(p_out));
        }
        patch.insert("browserProfiles".into(), Value::Array(out));
    }

    Ok(patch)
}

fn is_openrouter_model_id(s: &str) -> bool {
    let Some((vendor, model)) = s.split_once('/') else {
        return false;
    };
    !vendor.is_empty()
        && vendor.as_bytes()[0].is_ascii_alphanumeric()
        && vendor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        && !model.is_empty()
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

fn parse_image_model_id(v: &Value, path: &str, reject_key: bool) -> Result<String, PatchFailure> {
    let s = trim(as_str_field(v, path)?);
    if utf16_len(s) > 200 {
        return Err(bad_req(format!("{path} too long")));
    }
    if s.contains('\r') || s.contains('\n') || s.contains('\0') {
        return Err(bad_req(format!(
            "{path} Use a model ID without control characters"
        )));
    }
    if reject_key && looks_like_api_key(s) {
        return Err(bad_req(format!(
            "{path} This looks like an API key, not a model ID: paste the key in the key field instead"
        )));
    }
    Ok(s.to_owned())
}

fn parse_image_slot(v: &Value, path: &str) -> Result<Obj, PatchFailure> {
    let map = as_obj_field(v, path)?;
    check_strict_keys(map, &["provider", "model"], path)?;
    let p = as_str_field(
        map.get("provider").ok_or_else(|| {
            bad_req(format!(
                "{path}.provider Invalid input: expected string, received undefined"
            ))
        })?,
        &format!("{path}.provider"),
    )?;
    if !IMAGE_PROVIDERS.contains(&p) {
        return Err(bad_enum(&format!("{path}.provider"), IMAGE_PROVIDERS));
    }
    let mut out = Obj::new();
    out.insert("provider".into(), Value::from(p));
    if let Some(m) = map.get("model") {
        out.insert(
            "model".into(),
            Value::from(parse_image_model_id(m, &format!("{path}.model"), true)?),
        );
    }
    Ok(out)
}

fn parse_image_gen_patch(v: &Value) -> Result<Obj, PatchFailure> {
    let map = as_obj_field(v, "imageGen")?;
    let mut out = Obj::new();
    let mut primary_slot: Option<Obj> = None;
    let mut fallback_slot: Option<Obj> = None;
    if let Some(p) = map.get("primary") {
        let slot = parse_image_slot(p, "imageGen.primary")?;
        primary_slot = Some(slot.clone());
        out.insert("primary".into(), Value::Object(slot));
    }
    if let Some(f) = map.get("fallback") {
        if f.is_null() {
            out.insert("fallback".into(), Value::Null);
        } else {
            let slot = parse_image_slot(f, "imageGen.fallback")?;
            fallback_slot = Some(slot.clone());
            out.insert("fallback".into(), Value::Object(slot));
        }
    }
    if let Some(m) = map.get("maxPerTurn") {
        out.insert(
            "maxPerTurn".into(),
            Value::from(as_int_in(m, 1, 10, "imageGen.maxPerTurn")?),
        );
    }
    if let Some(c) = map.get("complexity") {
        let s = as_str_field(c, "imageGen.complexity")?;
        if !IMAGE_COMPLEXITIES.contains(&s) {
            return Err(bad_enum("imageGen.complexity", IMAGE_COMPLEXITIES));
        }
        out.insert("complexity".into(), Value::from(s));
    }
    let legacy_provider = if let Some(p) = map.get("provider") {
        let s = as_str_field(p, "imageGen.provider")?;
        if !matches!(s, "openai" | "xai" | "custom") {
            return Err(bad_enum("imageGen.provider", &["openai", "xai", "custom"]));
        }
        Some(s)
    } else {
        None
    };
    for key in ["key", "geminiKey", "customApiKey"] {
        if let Some(val) = map.get(key) {
            out.insert(
                key.into(),
                Value::from(as_str_field(val, &format!("imageGen.{key}"))?),
            );
        }
    }
    if let Some(cu) = map.get("customUrl") {
        let s = trim(as_str_field(cu, "imageGen.customUrl")?);
        if utf16_len(s) > 2048 {
            return Err(bad_req("imageGen.customUrl too long"));
        }
        if s.is_empty() {
            out.insert("customUrl".into(), Value::from(""));
        } else {
            let normalized = normalize_image_generation_url(s)
                .map_err(|msg| bad_req(format!("imageGen.customUrl {msg}")))?;
            out.insert("customUrl".into(), Value::from(normalized));
        }
    }
    let custom_model = if let Some(cm) = map.get("customModel") {
        Some(parse_image_model_id(cm, "imageGen.customModel", true)?)
    } else {
        None
    };
    let typed = [&primary_slot, &fallback_slot]
        .into_iter()
        .flatten()
        .find_map(|slot| {
            (get_str(slot, "provider") == Some("custom"))
                .then(|| get_str(slot, "model").filter(|m| !m.is_empty()))
                .flatten()
                .map(str::to_owned)
        });
    let remembered = typed.or_else(|| {
        if legacy_provider.is_some_and(|p| p != "custom") {
            None
        } else {
            custom_model
        }
    });
    if let Some(cm) = remembered {
        out.insert("customModel".into(), Value::from(cm));
    }
    if let Some(lp) = legacy_provider
        && primary_slot.is_none()
    {
        out.insert("primary".into(), json!({ "provider": lp }));
    }
    Ok(out)
}

fn decider_save_patch(
    patch: &Obj,
    current: Option<&Obj>,
    fallback_here: bool,
) -> Result<Obj, PatchFailure> {
    let mut next = patch.clone();
    for field in [
        "key",
        "workersAiToken",
        "openrouterKey",
        "customKey",
        "workersAiAccountId",
    ] {
        if let Some(s) = get_str(patch, field) {
            next.insert(field.into(), Value::from(trim(s)));
        }
    }
    let key_fields = ["key", "workersAiToken", "openrouterKey", "customKey"];
    let saving = key_fields
        .iter()
        .any(|f| get_str(&next, f).is_some_and(|s| !s.is_empty()));
    let clearing = key_fields.iter().any(|f| get_str(&next, f) == Some(""));
    let after = |field: &str| -> String {
        if let Some(s) = get_str(&next, field) {
            s.to_owned()
        } else {
            current
                .and_then(|c| get_str(c, field))
                .map(trim)
                .unwrap_or("")
                .to_owned()
        }
    };
    let own_after = !after("key").is_empty()
        || !after("openrouterKey").is_empty()
        || (!after("workersAiToken").is_empty() && !after("workersAiAccountId").is_empty())
        || (!after("customKey").is_empty() && !after("customBaseUrl").is_empty());
    let workers_ai_account_after = after("workersAiAccountId");
    let custom_base_url_after = after("customBaseUrl");
    if patch.contains_key("openrouterModel") && !patch.contains_key("openrouterApi") {
        next.insert("openrouterApi".into(), Value::from("chat"));
    }
    if get_str(&next, "workersAiToken").is_some_and(|s| !s.is_empty())
        && workers_ai_account_after.is_empty()
    {
        return Err(PatchFailure::Http {
            status: 400,
            body: json!({
                "error": "Add your Cloudflare account ID with the token.",
                "errorKey": "serverError.decider.accountRequired",
            }),
        });
    }
    if get_str(&next, "customKey").is_some_and(|s| !s.is_empty())
        && !is_custom_decider_endpoint_safe(&custom_base_url_after)
    {
        return Err(PatchFailure::Http {
            status: 400,
            body: json!({
                "error": "Add the endpoint's base URL (https, or http to this machine) with the key.",
                "errorKey": "serverError.decider.baseUrlRequired",
            }),
        });
    }
    let cur_jobs = current
        .and_then(|c| c.get("jobs"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if saving {
        if !patch.contains_key("enabled") {
            next.insert("enabled".into(), Value::Bool(true));
        }
        let mut merged_jobs = cur_jobs;
        merged_jobs.insert("roomRouting".into(), Value::Bool(true));
        if let Some(pj) = patch.get("jobs").and_then(Value::as_object) {
            for (k, v) in pj {
                merged_jobs.insert(k.clone(), v.clone());
            }
        }
        next.insert("jobs".into(), Value::Object(merged_jobs));
    } else if clearing {
        if !own_after && !fallback_here {
            next.insert("enabled".into(), Value::Bool(false));
        }
    } else if let Some(pj) = patch.get("jobs").and_then(Value::as_object) {
        let mut merged_jobs = cur_jobs;
        for (k, v) in pj {
            merged_jobs.insert(k.clone(), v.clone());
        }
        next.insert("jobs".into(), Value::Object(merged_jobs));
    }
    if next.get("enabled").and_then(Value::as_bool) == Some(true)
        && !saving
        && !own_after
        && !fallback_here
    {
        return Err(PatchFailure::Http {
            status: 400,
            body: json!({
                "error": "Save a Cloudflare Workers AI, Jev or OpenRouter key before turning on fast decisions.",
                "errorKey": "serverError.decider.keyRequired",
            }),
        });
    }
    Ok(next)
}

fn browser_profile_partition_id(profile: &Obj) -> &str {
    get_str(profile, "partitionId")
        .or_else(|| get_str(profile, "id"))
        .unwrap_or("")
}

fn browser_profile_replacement_conflict(current: &[Obj], next: &[Obj]) -> Option<String> {
    let logical_owner: HashMap<String, usize> = next
        .iter()
        .enumerate()
        .filter_map(|(i, p)| Some((get_str(p, "id")?.to_ascii_lowercase(), i)))
        .collect();
    let mut partition_owner: HashMap<String, usize> = HashMap::new();
    for (idx, p) in next.iter().enumerate() {
        let part = browser_profile_partition_id(p);
        let folded = part.to_ascii_lowercase();
        if let Some(&prev) = partition_owner.get(&folded)
            && prev != idx
        {
            return Some(format!(
                "browser profiles cannot share the durable session “{part}”"
            ));
        }
        partition_owner.insert(folded.clone(), idx);
        if let Some(&other) = logical_owner.get(&folded)
            && other != idx
        {
            let other_id = get_str(&next[other], "id").unwrap_or("");
            return Some(format!(
                "browser profile id “{other_id}” is already used by another durable session"
            ));
        }
    }
    let current_ids: HashSet<&str> = current.iter().filter_map(|p| get_str(p, "id")).collect();
    let next_ids: HashSet<&str> = next.iter().filter_map(|p| get_str(p, "id")).collect();
    let removed_parts: HashSet<String> = current
        .iter()
        .filter(|p| get_str(p, "id").is_some_and(|id| !next_ids.contains(id)))
        .map(|p| browser_profile_partition_id(p).to_ascii_lowercase())
        .collect();
    for p in next {
        let id = get_str(p, "id").unwrap_or("");
        if !current_ids.contains(id)
            && removed_parts.contains(&browser_profile_partition_id(p).to_ascii_lowercase())
        {
            let name = get_str(p, "name").unwrap_or("");
            return Some(format!(
                "browser profile “{name}” cannot reuse a session that is being erased; delete it first, then add the new profile"
            ));
        }
    }
    None
}

fn stored_image_keys(disk: &Obj) -> HashSet<String> {
    let mut keys = HashSet::new();
    for val in [
        nested_str(disk, "imageGen", "key"),
        nested_str(disk, "imageGen", "geminiKey"),
        nested_str(disk, "imageGen", "customApiKey"),
        nested_str(disk, "xai", "key"),
        nested_str(disk, "openrouter", "key"),
    ]
    .into_iter()
    .flatten()
    {
        let t = trim(val);
        if !t.is_empty() {
            keys.insert(t.to_owned());
        }
    }
    keys
}

/// Result of applying a `PUT/PATCH /api/config` save.
pub struct SavedConfigOutcome {
    pub before_disk: Value,
    pub after_disk: Value,
    pub clear_voice_selections: bool,
    pub retained_browser_profiles: Option<HashSet<String>>,
}

/// Applies `PUT/PATCH /api/config` (`server/routes/config.ts:139-705` + `saveConfig`).
#[allow(clippy::too_many_arguments)]
pub fn apply_config_patch(
    state: &mut AppConfigState,
    voice: &mut VoicePlace,
    body: &Value,
    external_secret_storage: bool,
    checked_nbd_selection: Option<Obj>,
    busy_bots: &[(String, Option<String>, bool)],
) -> Result<SavedConfigOutcome, PatchFailure> {
    let mut patch = parse_config_patch(body)?;
    if let Some(refusal) =
        sign_in_env_refusal(patch.get("signIn").and_then(Value::as_object), &state.env)
    {
        return Err(PatchFailure::Http {
            status: 409,
            body: json!({ "error": refusal, "code": "signin_env" }),
        });
    }
    if let Some(sel) = checked_nbd_selection
        && let Some(nbd) = patch
            .get_mut("newBotDefaults")
            .and_then(Value::as_object_mut)
        && let Some(prof) = nbd.get_mut("profile").and_then(Value::as_object_mut)
    {
        prof.insert("modelSelection".into(), Value::Object(sel));
    }
    if patch
        .get("automaticRecovery")
        .and_then(Value::as_object)
        .and_then(|r| r.get("enabled"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Err(PatchFailure::NotPorted(
            "enabling automaticRecovery checks backup model availability (F15)".to_owned(),
        ));
    }
    if patch.is_empty() {
        return Err(bad_req("nothing to save"));
    }

    let cfg = state.load_effective_config(voice);
    let voice_loaded = voice.load().map_err(PatchFailure::NotPorted)?;

    if let Some(dec_patch) = patch.get("decider").and_then(Value::as_object).cloned() {
        let borrowed =
            shared_openrouter_key(&cfg).is_some() || gemini_decider_account(&cfg).is_some();
        let fallback_here = decider_included_here(&state.env) || borrowed;
        let planned = decider_save_patch(
            &dec_patch,
            cfg.get("decider").and_then(Value::as_object),
            fallback_here,
        )?;
        patch.insert("decider".into(), Value::Object(planned));
    }

    let current_tts_provider = crate::voice::provider(&voice_loaded);
    let requested_tts_provider = nested_str(&patch, "tts", "provider").map(str::to_owned);
    let changing_voice_provider = requested_tts_provider
        .as_deref()
        .is_some_and(|p| p != current_tts_provider);
    if changing_voice_provider
        && let Some(tts_patch) = patch.get_mut("tts").and_then(Value::as_object_mut)
    {
        if !tts_patch.contains_key("voice") {
            let next_voice = if requested_tts_provider.as_deref() == Some("deepseek") {
                crate::voice::DEFAULT_DEEPSEEK_VOICE
            } else {
                ""
            };
            tts_patch.insert("voice".into(), Value::from(next_voice));
        }
        if !tts_patch.contains_key("model") {
            tts_patch.insert("model".into(), Value::from(""));
        }
        *tts_patch = reorder_tts_object(tts_patch);
    }

    // Browser profiles concurrency & validation checks
    let current_profiles: Vec<Obj> = cfg
        .get("browserProfiles")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(|v| v.as_object().cloned()).collect())
        .unwrap_or_default();
    let mut retained_browser_profiles: Option<HashSet<String>> = None;
    let mut removed_profile_ids: Vec<String> = Vec::new();
    let mut browser_choice_changed: Vec<String> = Vec::new();

    if let Some(next_arr) = patch.get("browserProfiles").and_then(Value::as_array) {
        if let Some(expected) = body.get("expectedBrowserProfiles") {
            let cur_projected: Vec<Value> = current_profiles
                .iter()
                .map(|p| {
                    let mut m = Obj::new();
                    if let Some(id) = p.get("id") {
                        m.insert("id".into(), id.clone());
                    }
                    if let Some(name) = p.get("name") {
                        m.insert("name".into(), name.clone());
                    }
                    if let Some(b) = p.get("browser").filter(|b| !b.is_null()) {
                        m.insert("browser".into(), b.clone());
                    }
                    Value::Object(m)
                })
                .collect();
            if expected != &Value::Array(cur_projected) {
                return Err(conflict(
                    "Browser profiles changed in another window. Review the refreshed list and try again.",
                ));
            }
        }
        let next_objs: Vec<Obj> = next_arr
            .iter()
            .filter_map(|v| v.as_object().cloned())
            .collect();
        let next_ids: HashSet<String> = next_objs
            .iter()
            .filter_map(|p| get_str(p, "id").map(str::to_owned))
            .collect();
        for cur in &current_profiles {
            if let Some(id) = get_str(cur, "id")
                && !next_ids.contains(id)
            {
                removed_profile_ids.push(id.to_owned());
            }
        }
        for next_p in &next_objs {
            if let Some(id) = get_str(next_p, "id")
                && let Some(cur) = current_profiles
                    .iter()
                    .find(|c| get_str(c, "id") == Some(id))
                && get_str(cur, "browser") != get_str(next_p, "browser")
            {
                browser_choice_changed.push(id.to_owned());
            }
        }
        let next_with_parts: Vec<Obj> = next_objs
            .iter()
            .map(|p| {
                let mut m = p.clone();
                if let Some(id) = get_str(p, "id")
                    && let Some(part) = current_profiles
                        .iter()
                        .find(|c| get_str(c, "id") == Some(id))
                        .and_then(|c| get_str(c, "partitionId"))
                {
                    m.insert("partitionId".into(), Value::from(part));
                }
                m
            })
            .collect();
        if let Some(err) = browser_profile_replacement_conflict(&current_profiles, &next_with_parts)
        {
            return Err(conflict(err));
        }
        for (bot_name, bot_profile, _browser_on) in busy_bots {
            if let Some(bp) = bot_profile
                && bp != "guest"
                && !next_ids.contains(bp)
            {
                return Err(conflict(format!(
                    "stop {bot_name}'s turn before removing its browser profile"
                )));
            }
        }
        for (bot_name, bot_profile, _browser_on) in busy_bots {
            if let Some(bp) = bot_profile
                && browser_choice_changed.contains(bp)
            {
                return Err(conflict(format!(
                    "stop {bot_name}'s turn before changing its browser"
                )));
            }
        }
        retained_browser_profiles = Some(next_ids);
    }

    // Switching browserEngine.engine check
    let cur_browser_engine = cfg
        .get("browserEngine")
        .and_then(Value::as_object)
        .and_then(|b| get_str(b, "engine"))
        .filter(|e| *e == "chrome")
        .unwrap_or("agent-browser");
    let req_browser_engine = nested_str(&patch, "browserEngine", "engine");
    if let Some(next_eng) = req_browser_engine
        && next_eng != cur_browser_engine
    {
        for (bot_name, _bp, browser_on) in busy_bots {
            if *browser_on {
                return Err(conflict(format!(
                    "stop {bot_name}'s turn before switching the browser"
                )));
            }
        }
        if next_eng == "chrome" {
            return Err(PatchFailure::NotPorted(
                "switching browserEngine.engine to chrome probes local Chrome".to_owned(),
            ));
        }
    }

    // External-network & container/Electron NotPorted boundaries (checked AFTER schema validation).
    if let Some(box_patch) = patch.get_mut("box").and_then(Value::as_object_mut)
        && let Some(tok) = get_str(box_patch, "token").map(trim).map(str::to_owned)
    {
        box_patch.insert("token".into(), Value::from(tok.as_str()));
        let cur_tok = nested_str(&cfg, "box", "token").map(trim).unwrap_or("");
        if tok != cur_tok {
            return Err(PatchFailure::NotPorted(
                "changing box.token requires boat.dev credential and sandbox verification"
                    .to_owned(),
            ));
        }
    }
    let cur_vps = vps_ssh_alias(&cfg);
    if patch.contains_key("vps") {
        let next_vps = nested_str(&patch, "vps", "sshAlias").filter(|a| is_valid_ssh_alias(a));
        if next_vps != cur_vps && cur_vps.is_some() {
            return Err(PatchFailure::NotPorted(
                "changing an existing vps.sshAlias checks managed VPS computers over SSH"
                    .to_owned(),
            ));
        }
    }
    let cur_lvm_mode = cfg
        .get("localVm")
        .and_then(Value::as_object)
        .and_then(|l| get_str(l, "mode"))
        .unwrap_or("shared");
    if cur_lvm_mode == "per-bot" && nested_str(&patch, "localVm", "mode") == Some("shared") {
        return Err(PatchFailure::NotPorted(
            "switching localVm.mode from per-bot to shared inspects container runtime".to_owned(),
        ));
    }
    if let Some(comp_patch) = patch.get_mut("composio").and_then(Value::as_object_mut)
        && let Some(key) = get_str(comp_patch, "apiKey").map(str::to_owned)
    {
        if !trim(&key).is_empty() {
            return Err(PatchFailure::NotPorted(
                "saving a non-empty composio.apiKey verifies it with Composio".to_owned(),
            ));
        }
        comp_patch.insert("apiKey".into(), Value::from(""));
        comp_patch.insert("sessionId".into(), Value::from(""));
    }
    if nested_str(&patch, "postiz", "key").is_some_and(|k| !trim(k).is_empty()) {
        return Err(PatchFailure::NotPorted(
            "saving a non-empty postiz.key verifies it with Postiz".to_owned(),
        ));
    }
    if let Some(tts_patch) = patch.get_mut("tts").and_then(Value::as_object_mut) {
        if get_str(tts_patch, "key").is_some_and(|k| !trim(k).is_empty()) {
            return Err(PatchFailure::NotPorted(
                "saving a non-empty tts.key verifies it with ElevenLabs".to_owned(),
            ));
        }
        if get_str(tts_patch, "fishKey").is_some_and(|k| !trim(k).is_empty()) {
            return Err(PatchFailure::NotPorted(
                "saving a non-empty tts.fishKey verifies it with Fish Audio".to_owned(),
            ));
        }
        if let Some(gk) = get_str(tts_patch, "geminiKey").map(trim).map(str::to_owned) {
            tts_patch.insert("geminiKey".into(), Value::from(gk.as_str()));
            if !gk.is_empty() {
                return Err(PatchFailure::NotPorted(
                    "saving a non-empty tts.geminiKey verifies it with Gemini".to_owned(),
                ));
            }
        }
    }
    if let Some(dec_patch) = patch.get("decider").and_then(Value::as_object) {
        for key_field in ["customKey", "key", "workersAiToken", "openrouterKey"] {
            if get_str(dec_patch, key_field).is_some_and(|k| !trim(k).is_empty()) {
                return Err(PatchFailure::NotPorted(format!(
                    "saving a non-empty decider.{key_field} tests it over the network"
                )));
            }
        }
    }
    if !removed_profile_ids.is_empty() {
        return Err(PatchFailure::NotPorted(
            "removing existing browserProfiles requires Electron partition cleanup".to_owned(),
        ));
    }

    // Merge opencodeGo.providerKeys
    if let Some(pk) = patch
        .get("opencodeGo")
        .and_then(Value::as_object)
        .and_then(|o| o.get("providerKeys"))
        .and_then(Value::as_object)
        .cloned()
    {
        let merged = merge_open_code_provider_keys(&cfg, &pk).map_err(bad_req)?;
        if let Some(oc) = patch.get_mut("opencodeGo").and_then(Value::as_object_mut) {
            oc.insert("providerKeys".into(), Value::Object(merged));
        }
    }

    // Apply liveSavePatch
    if let Some(live_patch) = patch.get("live").and_then(Value::as_object).cloned() {
        let planned =
            crate::live::live_save_patch(cfg.get("live").and_then(Value::as_object), live_patch)
                .map_err(bad_req)?;
        patch.insert("live".into(), Value::Object(planned));
    }

    // Prepare persisted patch (tombstone credentials if `?secretStorage=external`)
    if let Some(tts_patch) = patch.get_mut("tts").and_then(Value::as_object_mut) {
        *tts_patch = reorder_tts_object(tts_patch);
    }
    let mut persisted = patch.clone();
    if external_secret_storage {
        tombstone_external_secrets(&mut persisted);
    }

    // Read current config.json and merge (`saveConfig`, `server/config.ts:884-999`).
    let config_path = state.data_dir.join("config.json");
    let file = read_config_file(&state.data_dir).map_err(|err| PatchFailure::Http {
        status: 500,
        body: json!({ "error": err }),
    })?;
    if !file.missing && file.disk.is_none() {
        return Err(PatchFailure::Http {
            status: 500,
            body: json!({
                "error": format!(
                    "The settings file {} was left as it is because it is not a settings file, so nothing was saved.",
                    config_path.display()
                )
            }),
        });
    }
    let mut disk = file.disk.unwrap_or_default();
    let before_disk = Value::Object(disk.clone());
    let image_keys_before = stored_image_keys(&disk);

    const MERGE_SECTIONS: &[&str] = &[
        "xai",
        "anthropic",
        "mistral",
        "cerebras",
        "treg",
        "postiz",
        "groq",
        "greenference",
        "modelgo",
        "meta",
        "deepseek",
        "openai",
        "openrouter",
        "openaiCompat",
        "composio",
        "box",
        "opencodeGo",
        "tts",
        "decider",
        "imageGen",
        "live",
        "profile",
        "rooms",
        "mcp",
        "threads",
        "context",
        "memory",
        "localVm",
        "features",
        "budgets",
        "billing",
        "decisions",
        "loopGuard",
        "onboarding",
        "browserEngine",
        "newBots",
        "safetyFloor",
    ];
    for key in MERGE_SECTIONS {
        let Some(section) = persisted.get(*key).and_then(Value::as_object) else {
            continue;
        };
        let existing_ok = disk.get(*key).and_then(Value::as_object).is_some();
        let mut merged = disk
            .get(*key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if *key == "threads" && !existing_ok {
            merged.insert(
                "maxConcurrentPerBot".into(),
                Value::from(default_bot_threads(&state.env)),
            );
        }
        let existing_egress = if *key == "browserEngine" {
            merged.get("egress").and_then(Value::as_object).cloned()
        } else {
            None
        };
        for (sk, sv) in section {
            if sv.is_null() {
                merged.shift_remove(sk);
            } else {
                merged.insert(sk.clone(), sv.clone());
            }
        }
        if *key == "browserEngine"
            && let Some(patch_egress) = section.get("egress").and_then(Value::as_object)
        {
            let mut merged_egress = existing_egress.unwrap_or_default();
            for (ek, ev) in patch_egress {
                merged_egress.insert(ek.clone(), ev.clone());
            }
            merged.insert("egress".into(), Value::Object(merged_egress));
        }
        disk.insert((*key).to_owned(), Value::Object(merged));
    }

    // `keepKeysOutOfImageModels`: reject image model equal to any stored key.
    let mut all_image_keys = image_keys_before;
    all_image_keys.extend(stored_image_keys(&disk));
    let is_stored_key = |val: Option<&str>| {
        val.map(trim)
            .is_some_and(|s| !s.is_empty() && all_image_keys.contains(s))
    };
    if let Some(ig_patch) = persisted.get("imageGen").and_then(Value::as_object) {
        let primary_m = ig_patch
            .get("primary")
            .and_then(Value::as_object)
            .and_then(|s| get_str(s, "model"));
        let fallback_m = ig_patch
            .get("fallback")
            .and_then(Value::as_object)
            .and_then(|s| get_str(s, "model"));
        let custom_m = get_str(ig_patch, "customModel");
        if is_stored_key(primary_m) || is_stored_key(fallback_m) || is_stored_key(custom_m) {
            return Err(bad_req(
                "This is an API key, not a model ID: paste the key in the key field instead",
            ));
        }
    }
    if let Some(ig_disk) = disk.get_mut("imageGen").and_then(Value::as_object_mut) {
        for slot_name in ["primary", "fallback"] {
            if let Some(slot) = ig_disk.get_mut(slot_name).and_then(Value::as_object_mut)
                && is_stored_key(get_str(slot, "model"))
            {
                slot.shift_remove("model");
            }
        }
        if is_stored_key(get_str(ig_disk, "customModel")) {
            ig_disk.shift_remove("customModel");
        }
    }

    if let Some(vps_patch) = persisted.get("vps").and_then(Value::as_object) {
        let mut next_vps = Obj::new();
        if let Some(alias) = get_str(vps_patch, "sshAlias").filter(|a| !a.is_empty()) {
            next_vps.insert("sshAlias".into(), Value::from(alias));
        }
        disk.insert("vps".into(), Value::Object(next_vps));
    }
    for key in [
        "language",
        "computerName",
        "everyBotRules",
        "vpsServers",
        "signIn",
        "automaticRecovery",
        "cacheKeepWarm",
        "usageCaps",
        "burst",
    ] {
        if let Some(v) = persisted.get(key) {
            disk.insert(key.into(), v.clone());
        }
    }
    if let Some(dms) = persisted.get("defaultModelSelection") {
        disk.insert("defaultModelSelection".into(), dms.clone());
        if let Some(nbd) = disk
            .get_mut("newBotDefaults")
            .and_then(Value::as_object_mut)
            && let Some(prof) = nbd.get_mut("profile").and_then(Value::as_object_mut)
        {
            prof.insert("modelSelection".into(), dms.clone());
        }
    }
    if let Some(nbd) = persisted.get("newBotDefaults") {
        disk.insert("newBotDefaults".into(), nbd.clone());
        if let Some(ms) = nbd
            .get("profile")
            .and_then(Value::as_object)
            .and_then(|p| p.get("modelSelection"))
        {
            disk.insert("defaultModelSelection".into(), ms.clone());
        } else {
            disk.shift_remove("defaultModelSelection");
        }
    }
    if let Some(next_profiles_val) = persisted.get("browserProfiles").and_then(Value::as_array) {
        let existing_map: HashMap<String, String> = current_profiles
            .iter()
            .filter_map(|p| {
                Some((
                    get_str(p, "id")?.to_owned(),
                    get_str(p, "partitionId")?.to_owned(),
                ))
            })
            .collect();
        let next_profiles: Vec<Value> = next_profiles_val
            .iter()
            .filter_map(|v| v.as_object().cloned())
            .map(|mut p| {
                if let Some(id) = get_str(&p, "id")
                    && let Some(part) = existing_map.get(id)
                {
                    p.insert("partitionId".into(), Value::from(part.as_str()));
                }
                Value::Object(p)
            })
            .collect();
        disk.insert("browserProfiles".into(), Value::Array(next_profiles));
    }

    // Write backup (`0600`) and atomically write `config.json` (`0600`).
    let _ = std::fs::create_dir_all(&state.data_dir);
    if let Some(raw_text) = file.text.as_deref() {
        crate::config::write_config_backup(&config_path, raw_text).map_err(|err| {
            PatchFailure::Http {
                status: 500,
                body: json!({ "error": err }),
            }
        })?;
    }
    let after_disk = Value::Object(disk);
    let serialized =
        serde_json::to_string_pretty(&after_disk).map_err(|err| PatchFailure::Http {
            status: 500,
            body: json!({ "error": err.to_string() }),
        })?;
    crate::store::write_atomic_mode(&config_path, &serialized, 0o600).map_err(|err| {
        PatchFailure::Http {
            status: 500,
            body: json!({ "error": err }),
        }
    })?;

    // Sync credential env AFTER durable commit (with original `patch`, including external secrets).
    state.sync_credential_env(&patch, voice);

    Ok(SavedConfigOutcome {
        before_disk,
        after_disk,
        clear_voice_selections: changing_voice_provider,
        retained_browser_profiles,
    })
}

fn tombstone_external_secrets(persisted: &mut Obj) {
    let pairs = [
        ("openai", "key"),
        ("anthropic", "key"),
        ("openrouter", "key"),
        ("mistral", "key"),
        ("cerebras", "key"),
        ("groq", "key"),
        ("greenference", "key"),
        ("modelgo", "key"),
        ("meta", "key"),
        ("deepseek", "key"),
        ("openaiCompat", "key"),
        ("xai", "key"),
        ("composio", "apiKey"),
        ("box", "token"),
        ("opencodeGo", "apiKey"),
        ("tts", "key"),
        ("tts", "fishKey"),
        ("tts", "geminiKey"),
        ("decider", "key"),
        ("decider", "openrouterKey"),
        ("decider", "workersAiToken"),
        ("decider", "customKey"),
        ("imageGen", "key"),
        ("imageGen", "customApiKey"),
        ("imageGen", "geminiKey"),
        ("live", "key"),
        ("treg", "key"),
        ("postiz", "key"),
    ];
    for (section, field) in pairs {
        if let Some(sub) = persisted.get_mut(section).and_then(Value::as_object_mut)
            && sub.contains_key(field)
        {
            sub.insert(field.into(), Value::from(""));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_prefs_validates_strict_shape_and_known_keys() {
        let mut prefs = WindowPrefs::default();
        assert!(prefs.report(&json!({})).is_err());
        assert!(prefs.report(&json!({ "values": [], })).is_err());
        assert!(prefs.report(&json!({ "values": {}, "extra": 1 })).is_err());
        prefs
            .report(&json!({
                "values": {
                    "appearance.skin": "midnight",
                    "appearance.font": "inter",
                    "appearance.chatWidth": "wide",
                    "general.sendKey": "mod-enter",
                    "general.notificationSounds": true,
                    "appearance.pinnedPages": [{ "name": "Docs", "url": "https://example.com" }],
                    "general.talkShortcut": { "enabled": true, "key": "ctrl-opt-space" },
                    "unknown.pref": 42,
                    "appearance.skin.bad": "nope"
                }
            }))
            .expect("valid report");
        assert_eq!(prefs.get("appearance.skin"), Some(&json!("midnight")));
        assert_eq!(prefs.get("general.notificationSounds"), Some(&json!(true)));
        assert_eq!(prefs.get("unknown.pref"), None);
    }

    #[test]
    fn key_hint_and_without_key_hints_strip_all_last4() {
        assert_eq!(key_hint(Some("short")), None);
        assert_eq!(key_hint(Some("123456789012")), Some("9012".to_owned()));
        let status = json!({
            "openai": { "configured": true, "last4": "9012" },
            "savedKeys": { "ttsKey": { "configured": true, "last4": "abcd" } }
        });
        assert_eq!(
            without_key_hints(status),
            json!({
                "openai": { "configured": true },
                "savedKeys": { "ttsKey": { "configured": true } }
            })
        );
    }

    #[test]
    fn known_time_zone_accepts_iana_and_utc_only() {
        assert_eq!(known_time_zone(Some("UTC")).as_deref(), Some("UTC"));
        assert_eq!(
            known_time_zone(Some("America/New_York")).as_deref(),
            Some("America/New_York")
        );
        assert_eq!(known_time_zone(Some("IST")), None);
        assert_eq!(known_time_zone(Some("+09:00")), None);
    }
}
