//! Voice settings as the voice routes read them (`server/tts/index.ts`, `server/routes/tts.ts`,
//! `server/included-services.ts`, `loadConfig` in `server/config.ts`, feature F28): which provider
//! speaks, whether a voice is ready, the voices a provider lists without being asked over the
//! network, and the refusals a request gets when a key or a voice is missing.
//!
//! [`VoicePlace`] also holds what the original keeps in its process for Live calls: the environment
//! its saves change (`syncCredentialEnv`) and the phones the companion said were unpaired.
//!
//! `config.json` is read as `loadConfig` reads it: a file whose `tts`, `live`, `openai`, `deepseek` or
//! `xai` section the original's schema refuses is read as no settings at all, and the environment's
//! credentials win over the file. Other sections are not checked here.
//!
//! Not ported (refused as such): speaking, hearing, listing or adding voices through a provider, which
//! all go over the network or run a program; a request whose text this server would have to scrub of
//! saved secrets (the Vault and email accounts, `scrubHeldSecrets`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::js::{Obj, trim, utf16_len};

/// The environment names these settings read.
const ENV_NAMES: &[&str] = &[
    "OMB_TTS_KEY",
    "OMB_TTS_DEFAULT_VOICE",
    "OMB_FISH_AUDIO_API_KEY",
    "OMB_GEMINI_API_KEY",
    "OMB_OPENAI_API_KEY",
    "OMB_DEEPSEEK_API_KEY",
    "XAI_API_KEY",
    "OMB_OPENAI_LIVE_KEY",
    "OMB_LIVE_PROVIDER",
    "OMB_AZURE_OPENAI_LIVE_ENDPOINT",
    "OMB_AZURE_OPENAI_LIVE_DEPLOYMENT",
    "OMB_CUSTOM_LIVE_ENDPOINT",
    "OMB_CUSTOM_LIVE_MODEL",
    "OMB_FISH_LIVE_AGENT_ID",
];

/// `MAX_REVOKED_DEVICES` (`server/live-call-controller.ts`).
const MAX_REVOKED_DEVICES: usize = 200;

/// The files whose secrets the original scrubs out of spoken text (`HeldSecrets`, `emailService.scrub`).
const HELD_SECRET_FILES: &[&str] = &[
    "logins.json.enc",
    "member-secrets.json.enc",
    "email.json.enc",
];

/// Gemini's speaking voices (`server/tts/gemini.ts` `VOICES`).
const GEMINI_VOICES: &[&str] = &[
    "Zephyr",
    "Puck",
    "Charon",
    "Kore",
    "Fenrir",
    "Leda",
    "Orus",
    "Aoede",
    "Callirrhoe",
    "Autonoe",
    "Enceladus",
    "Iapetus",
    "Umbriel",
    "Algieba",
    "Despina",
    "Erinome",
    "Algenib",
    "Rasalgethi",
    "Laomedeia",
    "Achernar",
    "Alnilam",
    "Schedar",
    "Gacrux",
    "Pulcherrima",
    "Achird",
    "Zubenelgenubi",
    "Vindemiatrix",
    "Sadachbia",
    "Sadaltager",
    "Sulafat",
];

/// `OPENAI_VOICES` (`shared/openai-voice.ts`).
const OPENAI_VOICES: &[&str] = &[
    "alloy", "ash", "ballad", "coral", "echo", "sage", "shimmer", "verse", "marin", "cedar",
];

/// `DEEPSEEK_VOICES` and their labels (`shared/deepseek-voice.ts`, `server/tts/deepseek.ts`).
const DEEPSEEK_VOICES: &[(&str, &str)] = &[("stella", "Stella (female)"), ("tide", "Tide (male)")];

/// `NoVoiceConfigured("key")`'s words.
pub const NO_ELEVENLABS_KEY: &str =
    "Add an ElevenLabs key in Settings on the computer to turn on voice.";
const PICK_A_VOICE: &str = "Pick a voice in the agent profile.";

/// Where `config.json` stands.
pub(crate) struct ConfigFile {
    /// The file as read: none when it is missing, not valid JSON, or not an object.
    pub disk: Option<Obj>,
    /// Its text, when it is a JSON object (`readConfigFile`'s `ok`).
    pub text: Option<String>,
    /// Missing (`readConfigFile`'s `missing`).
    pub missing: bool,
}

/// What `loadConfig()` gives the voice and Live routes.
#[derive(Debug, Clone, Default)]
pub(crate) struct Loaded {
    /// `cfg.tts`, with the environment's keys and preset voice.
    pub tts: Obj,
    /// `cfg.live`, as `liveConfigSchema` keeps it and `liveConfigWithEnv` changes it.
    pub live: Obj,
    pub openai_key: Option<String>,
    pub deepseek_key: Option<String>,
    pub xai_key: Option<String>,
}

/// A voice credential (`ServiceCredential`).
pub(crate) struct Credential {
    pub token: String,
    pub included: bool,
}

/// One place's voice and Live call state.
#[derive(Debug)]
pub struct VoicePlace {
    data_dir: PathBuf,
    /// The environment the original's process would hold, as its saves change it.
    env: HashMap<String, String>,
    /// The plan's included voice token (`OMB_CLOUD_VOICE_URL` + `OMB_CLOUD_VOICE_TOKEN`, held at start).
    included_voice: Option<String>,
    /// `revokedDevices`: phones the companion said were unpaired, oldest first.
    revoked_devices: Vec<String>,
    /// `cfg.live?.provider` after this server saved Live settings (`liveScopeRefusal` reads it).
    pub(crate) saved_provider: Option<Option<String>>,
}

pub(crate) fn get_str<'a>(map: &'a Obj, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

/// A string that is not empty (`Boolean(value)`).
fn filled<'a>(map: &'a Obj, key: &str) -> Option<&'a str> {
    get_str(map, key).filter(|value| !value.is_empty())
}

/// `z.object({...}).optional()` of `config.json`: absent, or an object whose named keys are strings.
fn strings_only(section: Option<&Value>, keys: &[&str]) -> bool {
    match section {
        None => true,
        Some(Value::Object(map)) => keys
            .iter()
            .all(|key| map.get(*key).is_none_or(Value::is_string)),
        Some(_) => false,
    }
}

/// The `tts` section of `appConfigSchema` (`server/config.ts:352-366`).
fn tts_valid(section: Option<&Value>) -> bool {
    let Some(section) = section else {
        return true;
    };
    let Some(tts) = section.as_object() else {
        return false;
    };
    if !strings_only(
        Some(section),
        &["key", "fishKey", "geminiKey", "voice", "model"],
    ) {
        return false;
    }
    let one_of = |key: &str, allowed: &[&str]| {
        tts.get(key)
            .is_none_or(|value| value.as_str().is_some_and(|value| allowed.contains(&value)))
    };
    let base_url = tts.get("baseUrl").is_none_or(|value| {
        value.as_str().is_some_and(|url| {
            let url = trim(url);
            utf16_len(url) <= 2_048
                && (url.is_empty()
                    || url
                        .get(..7)
                        .is_some_and(|head| head.eq_ignore_ascii_case("http://"))
                    || url
                        .get(..8)
                        .is_some_and(|head| head.eq_ignore_ascii_case("https://")))
        })
    });
    let hear_language = tts.get("hearLanguage").is_none_or(|value| {
        value.as_str().is_some_and(|language| {
            let language = trim(language).to_lowercase();
            language.is_empty() && value.as_str() == Some("")
                || (2..=3).contains(&language.len())
                    && language.bytes().all(|b| b.is_ascii_lowercase())
        })
    });
    one_of(
        "provider",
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
    ) && base_url
        && one_of("hearWith", &["device", "elevenlabs"])
        && hear_language
        && one_of("fishModel", &["s2.1-pro", "s2.1-pro-free"])
        && tts.get("everyReply").is_none_or(Value::is_boolean)
}

/// A text field of the Live section: its key, whether it is trimmed, its most UTF-16 units and the
/// pattern it must match.
type LiveText = (&'static str, bool, Option<usize>, Option<fn(&str) -> bool>);

/// `liveConfigSchema.safeParse(section)` (`server/live-config.ts:9-26`): the section with its text
/// trimmed and any other key left out, or none when the schema refuses it.
pub(crate) fn parse_live(section: Option<&Value>) -> Option<Obj> {
    let Some(section) = section else {
        return Some(Obj::new());
    };
    let live = section.as_object()?;
    let mut out = Obj::new();
    // (key, trimmed, max UTF-16 units, pattern)
    let texts: [LiveText; 14] = [
        ("key", false, None, None),
        ("keyFor", false, Some(300), None),
        (
            "provider",
            false,
            None,
            Some(|p| ["openai", "azure", "fish", "gemini", "elevenlabs", "custom"].contains(&p)),
        ),
        ("azureEndpoint", true, Some(300), None),
        ("azureDeployment", true, Some(64), None),
        ("customEndpoint", true, Some(300), None),
        ("customModel", true, Some(64), None),
        ("fishAgentId", true, Some(128), None),
        ("fishAgentFor", false, Some(64), None),
        ("fishAgentLanguage", false, Some(8), None),
        ("elevenlabsAgentId", true, Some(128), None),
        ("elevenlabsAgentFor", false, Some(64), None),
        (
            "voice",
            true,
            Some(40),
            Some(|v| v.bytes().all(|b| b.is_ascii_lowercase())),
        ),
        (
            "geminiVoice",
            true,
            Some(40),
            Some(|v| v.bytes().all(|b| b.is_ascii_alphabetic())),
        ),
    ];
    for (key, trimmed, max, pattern) in texts {
        let Some(value) = live.get(key) else {
            continue;
        };
        let text = value.as_str()?;
        let text = if trimmed { trim(text) } else { text };
        if max.is_some_and(|max| utf16_len(text) > max) || pattern.is_some_and(|ok| !ok(text)) {
            return None;
        }
        out.insert(key.into(), Value::from(text));
    }
    if let Some(value) = live.get("readTypedReplies") {
        out.insert("readTypedReplies".into(), Value::Bool(value.as_bool()?));
    }
    if let Some(value) = live.get("idleMinutes") {
        let minutes = value
            .as_f64()
            .filter(|m| m.fract() == 0.0 && (1.0..=60.0).contains(m))?;
        out.insert("idleMinutes".into(), crate::js_text::number_value(minutes));
    }
    // `liveConfigSchema`'s order, which `zod` gives its output.
    let order = [
        "key",
        "keyFor",
        "provider",
        "azureEndpoint",
        "azureDeployment",
        "customEndpoint",
        "customModel",
        "fishAgentId",
        "fishAgentFor",
        "fishAgentLanguage",
        "elevenlabsAgentId",
        "elevenlabsAgentFor",
        "voice",
        "geminiVoice",
        "readTypedReplies",
        "idleMinutes",
    ];
    Some(
        order
            .iter()
            .filter_map(|key| {
                out.get(*key)
                    .map(|value| ((*key).to_owned(), value.clone()))
            })
            .collect(),
    )
}

/// Reads `config.json` as `readConfigFile` does (a leading byte order mark dropped). `Err` names what
/// this port does not read as the original does.
pub(crate) fn read_config_file(data_dir: &Path) -> Result<ConfigFile, String> {
    let path = data_dir.join("config.json");
    let text = match std::fs::read(&path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map_err(|_| "a config.json that is not UTF-8 text".to_owned())?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ConfigFile {
                disk: None,
                text: None,
                missing: true,
            });
        }
        Err(error) => return Err(format!("a config.json that could not be read ({error})")),
    };
    let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let parsed = match serde_json::from_str::<Value>(body) {
        Ok(value) => Some(value),
        Err(_) if crate::js_text::json_parse(body).is_some() => {
            return Err("a config.json this port does not read as JSON.parse does".to_owned());
        }
        Err(_) => None,
    };
    Ok(match parsed {
        Some(Value::Object(disk)) => ConfigFile {
            disk: Some(disk),
            text: Some(text),
            missing: false,
        },
        _ => ConfigFile {
            disk: None,
            text: None,
            missing: false,
        },
    })
}

/// `resolve(own, providerApi, included)` (`server/included-services.ts:79-86`).
fn resolve(own: Option<&str>, included: Option<&str>) -> Option<Credential> {
    match own.filter(|own| !own.is_empty()) {
        Some(own) => Some(Credential {
            token: own.to_owned(),
            included: included == Some(own),
        }),
        None => included.map(|token| Credential {
            token: token.to_owned(),
            included: true,
        }),
    }
}

impl VoicePlace {
    pub fn new(data_dir: &Path, env: &HashMap<String, String>) -> Self {
        let included_voice = match (
            env.get("OMB_CLOUD_VOICE_URL"),
            env.get("OMB_CLOUD_VOICE_TOKEN"),
        ) {
            (Some(url), Some(token))
                if !trim(url).trim_end_matches('/').is_empty() && !trim(token).is_empty() =>
            {
                Some(trim(token).to_owned())
            }
            _ => None,
        };
        Self {
            data_dir: data_dir.to_path_buf(),
            env: ENV_NAMES
                .iter()
                .filter_map(|name| {
                    env.get(*name)
                        .map(|value| ((*name).to_owned(), value.clone()))
                })
                .collect(),
            included_voice,
            revoked_devices: Vec::new(),
            saved_provider: None,
        }
    }

    pub(crate) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub(crate) fn env(&self, name: &str) -> Option<&str> {
        self.env.get(name).map(String::as_str)
    }

    /// `process.env[name] = value`, or `delete process.env[name]` for `None`.
    pub(crate) fn set_env(&mut self, name: &str, value: Option<&str>) {
        match value {
            Some(value) => {
                self.env.insert(name.to_owned(), value.to_owned());
            }
            None => {
                self.env.remove(name);
            }
        }
    }

    /// `voiceCredential(own)`.
    pub(crate) fn credential(&self, own: Option<&str>) -> Option<Credential> {
        resolve(own, self.included_voice.as_deref())
    }

    /// `loadConfig()` as far as the voice and Live routes read it.
    pub(crate) fn load(&self) -> Result<Loaded, String> {
        let file = read_config_file(&self.data_dir)?;
        let config = file.disk.unwrap_or_default();
        let live = parse_live(config.get("live"));
        let valid = tts_valid(config.get("tts"))
            && live.is_some()
            && strings_only(config.get("openai"), &["key"])
            && strings_only(config.get("deepseek"), &["key"])
            && strings_only(config.get("xai"), &["key", "url"]);
        let (config, live) = if valid {
            (config, live.unwrap_or_default())
        } else {
            (Obj::new(), Obj::new())
        };
        let section_key = |name: &str, env: &str| -> Option<String> {
            self.env(env).map(str::to_owned).or_else(|| {
                config
                    .get(name)
                    .and_then(Value::as_object)
                    .and_then(|section| get_str(section, "key"))
                    .map(str::to_owned)
            })
        };
        let mut tts = config
            .get("tts")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(url) = get_str(&tts, "baseUrl").map(|url| trim(url).to_owned()) {
            tts.insert("baseUrl".into(), Value::from(url));
        }
        if let Some(key) = self.env("OMB_TTS_KEY") {
            tts.insert("key".into(), Value::from(key));
        }
        let preset = self.env("OMB_TTS_DEFAULT_VOICE").map(trim).unwrap_or("");
        if !preset.is_empty()
            && trim(get_str(&tts, "voice").unwrap_or("")).is_empty()
            && get_str(&tts, "provider").unwrap_or("elevenlabs") == "elevenlabs"
        {
            tts.insert("voice".into(), Value::from(preset));
        }
        if let Some(key) = self.env("OMB_FISH_AUDIO_API_KEY") {
            tts.insert("fishKey".into(), Value::from(key));
        }
        if let Some(key) = self.env("OMB_GEMINI_API_KEY") {
            tts.insert("geminiKey".into(), Value::from(key));
        }
        let live = crate::live::live_config_with_env(live, self);
        // `fishKeyFromLiveKey`: a Fish Audio key saved as the Live key, while no other is saved.
        if get_str(&live, "keyFor") == Some("fish") {
            let saved = trim(get_str(&live, "key").unwrap_or(""));
            if !saved.is_empty() && trim(get_str(&tts, "fishKey").unwrap_or("")).is_empty() {
                tts.insert("fishKey".into(), Value::from(saved));
            }
        }
        Ok(Loaded {
            tts,
            live,
            openai_key: section_key("openai", "OMB_OPENAI_API_KEY"),
            deepseek_key: section_key("deepseek", "OMB_DEEPSEEK_API_KEY"),
            xai_key: section_key("xai", "XAI_API_KEY"),
        })
    }

    /// Whether the original would scrub saved secrets out of text here (`scrubHeldSecrets`).
    ///
    /// The Vault counts when it holds a value (`VaultStore.secretValues()`): a file that opens to no
    /// login, secret or connection masks nothing.
    pub(crate) fn holds_secrets(&self) -> bool {
        HELD_SECRET_FILES.iter().any(|name| {
            if *name == crate::vault::LOGINS_FILE {
                return match crate::vault::Vault::read(&self.data_dir) {
                    Ok(vault) => vault.holds_values(),
                    Err(_) => true,
                };
            }
            self.data_dir.join(name).exists()
        })
    }

    /// `revokedDevices.has(device)`.
    pub(crate) fn device_revoked(&self, device: &str) -> bool {
        self.revoked_devices.iter().any(|known| known == device)
    }

    /// `deviceRevoked(deviceId)`'s `revokedDevices.add`: a `Set`, so a phone already there keeps its place.
    pub(crate) fn revoke_device(&mut self, device: &str) {
        if !self.device_revoked(device) {
            self.revoked_devices.push(device.to_owned());
            if self.revoked_devices.len() > MAX_REVOKED_DEVICES {
                self.revoked_devices.remove(0);
            }
        }
    }
}

/// `voiceProvider(cfg)`.
pub(crate) fn provider(cfg: &Loaded) -> &str {
    match get_str(&cfg.tts, "provider") {
        Some(
            provider
            @ ("deepseek" | "gemini" | "openai" | "xai" | "fish" | "system" | "chatterbox"),
        ) => provider,
        _ => "elevenlabs",
    }
}

/// `systemVoicesAvailable()`.
fn system_voices_available() -> bool {
    cfg!(target_os = "macos")
}

/// `DEFAULT_DEEPSEEK_VOICE` (`shared/deepseek-voice.ts:4`).
pub(crate) const DEFAULT_DEEPSEEK_VOICE: &str = "stella";
const DEFAULT_GEMINI_MODEL: &str = "gemini-3.8-flash-lite-tts";
const DEFAULT_FISH_MODEL: &str = "s2.1-pro";

/// `providerConfigured(cfg)` (`server/tts/index.ts:48-58`).
pub(crate) fn provider_configured(place: &VoicePlace, cfg: &Loaded) -> bool {
    let has = |key: Option<&String>| key.is_some_and(|key| !key.is_empty());
    match provider(cfg) {
        "gemini" => filled(&cfg.tts, "geminiKey").is_some(),
        "openai" => has(cfg.openai_key.as_ref()),
        "deepseek" => has(cfg.deepseek_key.as_ref()),
        "xai" => has(cfg.xai_key.as_ref()),
        "system" => system_voices_available(),
        "chatterbox" => !trim(get_str(&cfg.tts, "baseUrl").unwrap_or("")).is_empty(),
        "fish" => filled(&cfg.tts, "fishKey").is_some(),
        _ => place.credential(get_str(&cfg.tts, "key")).is_some(),
    }
}

/// `voiceConfigured(cfg)` (`server/tts/index.ts:65-77`).
pub(crate) fn voice_configured(place: &VoicePlace, cfg: &Loaded) -> bool {
    let has = |key: Option<&String>| key.is_some_and(|key| !key.is_empty());
    let voice = filled(&cfg.tts, "voice");
    match provider(cfg) {
        "gemini" => {
            filled(&cfg.tts, "geminiKey").is_some()
                && voice.is_some_and(|v| GEMINI_VOICES.contains(&v))
        }
        "openai" => has(cfg.openai_key.as_ref()) && voice.is_some(),
        "deepseek" => {
            has(cfg.deepseek_key.as_ref())
                && voice.is_some_and(|v| DEEPSEEK_VOICES.iter().any(|(id, _)| *id == v))
        }
        "xai" => has(cfg.xai_key.as_ref()) && voice.is_some(),
        "system" => system_voices_available() && voice.is_some(),
        "chatterbox" => {
            !trim(get_str(&cfg.tts, "baseUrl").unwrap_or("")).is_empty() && voice.is_some()
        }
        "fish" => filled(&cfg.tts, "fishKey").is_some() && voice.is_some(),
        _ => place.credential(get_str(&cfg.tts, "key")).is_some() && voice.is_some(),
    }
}

/// `describeVoice(cfg)` (`server/tts/index.ts:104-120`).
pub(crate) fn describe_voice(place: &VoicePlace, cfg: &Loaded) -> Value {
    let prov = provider(cfg);
    let included = prov == "elevenlabs"
        && place
            .credential(get_str(&cfg.tts, "key"))
            .is_some_and(|cred| cred.included);
    let mut out = Obj::new();
    out.insert(
        "configured".into(),
        Value::Bool(provider_configured(place, cfg)),
    );
    out.insert("ready".into(), Value::Bool(voice_configured(place, cfg)));
    out.insert(
        "voice".into(),
        Value::from(get_str(&cfg.tts, "voice").unwrap_or("")),
    );
    out.insert("provider".into(), Value::from(prov));
    out.insert(
        "baseUrl".into(),
        Value::from(if prov == "chatterbox" {
            get_str(&cfg.tts, "baseUrl").unwrap_or("")
        } else {
            ""
        }),
    );
    let model = if prov == "gemini" {
        filled(&cfg.tts, "model").unwrap_or(DEFAULT_GEMINI_MODEL)
    } else if prov == "chatterbox" {
        get_str(&cfg.tts, "model").unwrap_or("")
    } else {
        ""
    };
    out.insert("model".into(), Value::from(model));
    if prov == "fish" {
        out.insert(
            "fishModel".into(),
            Value::from(get_str(&cfg.tts, "fishModel").unwrap_or(DEFAULT_FISH_MODEL)),
        );
    }
    if included {
        out.insert("included".into(), Value::Bool(true));
    }
    if cfg.tts.get("everyReply").and_then(Value::as_bool) == Some(true) {
        out.insert("everyReply".into(), Value::Bool(true));
    }
    if get_str(&cfg.tts, "hearWith") == Some("elevenlabs") {
        out.insert("hearWith".into(), Value::from("elevenlabs"));
    }
    if let Some(lang) = filled(&cfg.tts, "hearLanguage") {
        out.insert("hearLanguage".into(), Value::from(lang));
    }
    Value::Object(out)
}

/// `voiceReady(cfg, voiceId)` (`server/tts/index.ts:85-97`).
pub(crate) fn voice_ready(place: &VoicePlace, cfg: &Loaded, voice_id: Option<&str>) -> bool {
    let asked = voice_id.filter(|id| !id.is_empty());
    let chosen = asked.or_else(|| filled(&cfg.tts, "voice"));
    let has = |key: Option<&String>| key.is_some_and(|key| !key.is_empty());
    match provider(cfg) {
        "gemini" => {
            filled(&cfg.tts, "geminiKey").is_some()
                && chosen
                    .or_else(|| get_str(&cfg.tts, "voice"))
                    .is_some_and(|voice| GEMINI_VOICES.contains(&voice))
        }
        "openai" => has(cfg.openai_key.as_ref()) && chosen.is_some(),
        "deepseek" => {
            has(cfg.deepseek_key.as_ref())
                && DEEPSEEK_VOICES
                    .iter()
                    .any(|(id, _)| Some(*id) == deepseek_voice(cfg, voice_id))
        }
        "xai" => has(cfg.xai_key.as_ref()) && chosen.is_some(),
        "system" => system_voices_available() && chosen.is_some(),
        "chatterbox" => {
            !trim(get_str(&cfg.tts, "baseUrl").unwrap_or("")).is_empty() && chosen.is_some()
        }
        "fish" => filled(&cfg.tts, "fishKey").is_some() && chosen.is_some(),
        _ => place.credential(get_str(&cfg.tts, "key")).is_some() && chosen.is_some(),
    }
}

/// `deepseekVoice(cfg, voiceId)`: a bot's voice from another catalog speaks in the workspace's voice.
fn deepseek_voice<'a>(cfg: &'a Loaded, voice_id: Option<&'a str>) -> Option<&'a str> {
    match voice_id {
        Some(id) if DEEPSEEK_VOICES.iter().any(|(known, _)| *known == id) => Some(id),
        _ => Some(get_str(&cfg.tts, "voice").unwrap_or("")),
    }
}

/// `listVoices(cfg)` where it needs nothing outside: `Err` names what is not ported.
pub(crate) fn list_voices(place: &VoicePlace, cfg: &Loaded) -> Result<Vec<Value>, String> {
    let keyed = |key: Option<&String>| key.is_some_and(|key| !key.is_empty());
    match provider(cfg) {
        "gemini" if filled(&cfg.tts, "geminiKey").is_some() => Ok(GEMINI_VOICES
            .iter()
            .map(|id| json!({ "id": id, "label": id }))
            .collect()),
        "openai" if keyed(cfg.openai_key.as_ref()) => Ok(OPENAI_VOICES
            .iter()
            .map(|id| {
                let mut label = id[..1].to_uppercase();
                label.push_str(&id[1..]);
                json!({ "id": id, "label": label })
            })
            .collect()),
        "deepseek" if keyed(cfg.deepseek_key.as_ref()) => Ok(DEEPSEEK_VOICES
            .iter()
            .map(|(id, label)| json!({ "id": id, "label": label }))
            .collect()),
        "xai" if keyed(cfg.xai_key.as_ref()) => {
            Err("listing Grok voices, which asks xAI".to_owned())
        }
        "system" => Err("listing this computer's system voices, which runs a program".to_owned()),
        "chatterbox" if !trim(get_str(&cfg.tts, "baseUrl").unwrap_or("")).is_empty() => {
            Err("listing a Chatterbox server's voices, which asks that server".to_owned())
        }
        "fish" if filled(&cfg.tts, "fishKey").is_some() => {
            Err("listing Fish Audio voices, which asks Fish Audio".to_owned())
        }
        "elevenlabs" if place.credential(get_str(&cfg.tts, "key")).is_some() => {
            Err("listing ElevenLabs voices, which asks ElevenLabs".to_owned())
        }
        _ => Ok(Vec::new()),
    }
}

/// What `addSharedVoice` answers without a provider: `Err` names what is not ported.
pub(crate) fn add_voice_refusal(place: &VoicePlace, cfg: &Loaded) -> Result<String, String> {
    let credential = (provider(cfg) == "elevenlabs")
        .then(|| place.credential(get_str(&cfg.tts, "key")))
        .flatten();
    match credential {
        None => Ok(NO_ELEVENLABS_KEY.to_owned()),
        Some(_) => Err("adding a Voice Library voice, which asks ElevenLabs".to_owned()),
    }
}

/// What `tts.speak` answers before it would speak (`voiceFailure`): the status and body, or `Err`
/// naming what is not ported.
pub(crate) fn speak_refusal(
    place: &VoicePlace,
    cfg: &Loaded,
    voice_id: Option<&str>,
) -> Result<(u16, Value), String> {
    let refused = |message: &str| Ok((409, json!({ "error": message })));
    let chosen = voice_id
        .filter(|id| !id.is_empty())
        .or_else(|| filled(&cfg.tts, "voice"));
    let keyed = |key: Option<&String>| key.is_some_and(|key| !key.is_empty());
    match provider(cfg) {
        "gemini" => {
            if filled(&cfg.tts, "geminiKey").is_none() {
                return refused("Add a Gemini API key in Settings to use Gemini voice.");
            }
            let Some(voice) = chosen else {
                return refused(PICK_A_VOICE);
            };
            // `gemini.synthesize` refuses a voice it does not have before it asks Google.
            if !GEMINI_VOICES.contains(&voice) {
                return Ok((
                    502,
                    json!({ "error": "Pick a Gemini voice from the voice list." }),
                ));
            }
            Err("speaking with Gemini, which asks Google".to_owned())
        }
        "openai" => {
            if !keyed(cfg.openai_key.as_ref()) {
                return Ok((
                    409,
                    json!({
                        "error": "Add an OpenAI API key in Settings → AI to read replies aloud.",
                        "errorKey": "voice.openai.error.key",
                    }),
                ));
            }
            if !OPENAI_VOICES.contains(&chosen.unwrap_or("")) {
                return Ok((
                    502,
                    json!({
                        "error": "Choose an OpenAI voice before reading replies aloud.",
                        "errorKey": "voice.openai.error.voice",
                    }),
                ));
            }
            Err("speaking with OpenAI, which asks OpenAI".to_owned())
        }
        "deepseek" => {
            if !keyed(cfg.deepseek_key.as_ref()) {
                return refused(
                    "Add a DeepSeek API key in Settings → AI → Other services to use DeepSeek voice.",
                );
            }
            if !DEEPSEEK_VOICES
                .iter()
                .any(|(id, _)| Some(*id) == deepseek_voice(cfg, voice_id))
            {
                return refused("Choose Stella or Tide as the DeepSeek voice.");
            }
            Err("speaking with DeepSeek, which asks DeepSeek".to_owned())
        }
        "xai" => {
            if !keyed(cfg.xai_key.as_ref()) {
                return refused("Add an xAI key in Settings to use Grok voice.");
            }
            if chosen.is_none() {
                return refused(PICK_A_VOICE);
            }
            Err("speaking with Grok, which asks xAI".to_owned())
        }
        "system" => {
            if !system_voices_available() {
                return refused(NO_ELEVENLABS_KEY);
            }
            if chosen.is_none() {
                return refused(PICK_A_VOICE);
            }
            Err("speaking with a system voice, which runs a program".to_owned())
        }
        "chatterbox" => {
            if trim(get_str(&cfg.tts, "baseUrl").unwrap_or("")).is_empty() {
                return refused(
                    "Add the address of your Chatterbox server in Settings on the computer to turn on voice.",
                );
            }
            if chosen.is_none() {
                return refused(PICK_A_VOICE);
            }
            Err("speaking with a Chatterbox server, which asks that server".to_owned())
        }
        "fish" => {
            if filled(&cfg.tts, "fishKey").is_none() {
                return refused(
                    "Add a Fish Audio key in Settings on the computer to turn on voice.",
                );
            }
            if chosen.is_none() {
                return refused(PICK_A_VOICE);
            }
            Err("speaking with Fish Audio, which asks Fish Audio".to_owned())
        }
        _ => {
            if place.credential(get_str(&cfg.tts, "key")).is_none() {
                return refused(NO_ELEVENLABS_KEY);
            }
            if chosen.is_none() {
                return refused(PICK_A_VOICE);
            }
            Err("speaking with ElevenLabs, which asks ElevenLabs".to_owned())
        }
    }
}

/// What `POST /api/tts/transcribe` answers before it would hear anything: the user error key when
/// no service can hear here, or `Err` naming what is not ported.
pub(crate) fn transcribe_refusal(place: &VoicePlace, cfg: &Loaded) -> Result<&'static str, String> {
    let own_eleven = place.credential(get_str(&cfg.tts, "key"));
    let scribe_chosen = get_str(&cfg.tts, "hearWith") == Some("elevenlabs")
        && own_eleven.as_ref().is_some_and(|own| !own.included);
    let deepseek_key: Option<&str> = (!scribe_chosen && provider(cfg) == "deepseek")
        .then(|| cfg.deepseek_key.as_deref().unwrap_or(""));
    let key = if deepseek_key.is_none() && !scribe_chosen {
        filled(&cfg.tts, "fishKey")
    } else {
        None
    };
    let eleven = if key.is_some() || deepseek_key.is_some() {
        None
    } else {
        own_eleven.filter(|own| !own.included)
    };
    if deepseek_key == Some("") {
        return Ok("serverError.voice.deepseekKeyRequired");
    }
    if deepseek_key.is_none() && key.is_none() && eleven.is_none() {
        return Ok("serverError.voice.fishKeyRequired");
    }
    let _ = eleven.map(|credential| credential.token);
    Err("hearing speech through a provider, which sends the audio over the network".to_owned())
}

/// `userError(key)`'s English words (`server/user-errors.ts`).
pub(crate) fn user_error(key: &str) -> Value {
    let error = match key {
        "serverError.voice.utteranceTooLong" => "voice utterances are limited to 500 characters",
        "serverError.voice.deepseekKeyRequired" => {
            "Add a DeepSeek API key in Settings → AI → Other services to talk to your bots with DeepSeek voice."
        }
        _ => {
            "Add a Fish Audio or ElevenLabs key in Settings → AI → Other services to talk to your bots here."
        }
    };
    json!({ "error": error, "errorKey": key })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorded() -> Value {
        serde_json::from_str(include_str!("../tests/data/voice-cases.json"))
            .expect("recorded cases")
    }

    /// A fresh place holding `config` (none for null) with `env` as its environment.
    fn place_of(config: &Value, env: &Value) -> VoicePlace {
        let dir = std::env::temp_dir().join(format!("orb-voice-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("a folder");
        if let Some(text) = config.as_str() {
            std::fs::write(dir.join("config.json"), text).expect("written");
        }
        let env: HashMap<String, String> = env
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, value)| (name.clone(), value.as_str().unwrap_or("").to_owned()))
            .collect();
        VoicePlace::new(&dir, &env)
    }

    fn voice_id(recorded: &str) -> Option<&str> {
        (recorded != "-").then_some(recorded)
    }

    /// A recorded answer that needed a provider: the port refuses it as not ported.
    fn network(answer: &Value) -> bool {
        answer.as_str() == Some("network")
    }

    fn answer(status: u16, body: Value) -> Value {
        json!({ "status": status, "body": body })
    }

    #[test]
    fn recorded_places_replay() {
        let cases = recorded();
        let places = cases["places"].as_array().expect("places");
        assert!(places.len() > 500);
        let mut read = 0;
        for case in places {
            let place = place_of(&case["config"], &case["env"]);
            let Ok(cfg) = place.load() else {
                let _ = std::fs::remove_dir_all(place.data_dir());
                continue;
            };
            read += 1;
            for (id, want) in case["ready"].as_object().expect("ready") {
                assert_eq!(
                    Value::Bool(voice_ready(&place, &cfg, voice_id(id))),
                    *want,
                    "ready {id}: {case}"
                );
            }
            let voices = list_voices(&place, &cfg);
            if network(&case["voices"]) {
                assert!(voices.is_err(), "voices: {case}");
            } else {
                let voices = voices.expect("listed");
                assert_eq!(
                    answer(200, json!({ "voices": voices })),
                    case["voices"],
                    "voices: {case}"
                );
            }
            let add = add_voice_refusal(&place, &cfg);
            if network(&case["add"]) {
                assert!(add.is_err(), "add: {case}");
            } else {
                let add = add.expect("refused");
                assert_eq!(
                    answer(502, json!({ "error": add })),
                    case["add"],
                    "add: {case}"
                );
            }
            for (id, want) in case["speak"].as_object().expect("speak") {
                let got = speak_refusal(&place, &cfg, voice_id(id));
                if network(want) {
                    assert!(got.is_err(), "speak {id}: {case}");
                } else {
                    let (status, body) = got.expect("refused");
                    assert_eq!(answer(status, body), *want, "speak {id}: {case}");
                }
            }
            let heard = transcribe_refusal(&place, &cfg);
            if network(&case["transcribe"]) {
                assert!(heard.is_err(), "transcribe: {case}");
            } else {
                let key = heard.expect("refused");
                assert_eq!(
                    answer(409, user_error(key)),
                    case["transcribe"],
                    "transcribe: {case}"
                );
            }
            assert_eq!(
                crate::live::live_settings_for(&place, &cfg),
                case["live"],
                "live: {case}"
            );
            let _ = std::fs::remove_dir_all(place.data_dir());
        }
        // Every recorded place is read here but those this port refuses to read.
        assert!(read * 10 >= places.len() * 9, "{read} of {}", places.len());
    }

    #[test]
    fn recorded_live_settings_saves_replay() {
        let cases = recorded();
        for run in cases["saves"].as_array().expect("saves") {
            let mut place = place_of(&run["config"], &run["env"]);
            for step in run["steps"].as_array().expect("steps") {
                let got = match crate::live::parse_settings(Some(&step["body"])) {
                    Err(error) => answer(400, json!({ "error": error })),
                    Ok(patch) if patch.is_empty() => {
                        answer(400, json!({ "error": "nothing to save" }))
                    }
                    Ok(patch) => {
                        let current = place.load().expect("read").live;
                        crate::live::save_live_settings(&mut place, &current, patch)
                            .expect("saved");
                        let cfg = place.load().expect("read");
                        answer(
                            200,
                            json!({ "live": crate::live::live_settings_for(&place, &cfg) }),
                        )
                    }
                };
                assert_eq!(got, step["answer"], "{step}");
                let saved = std::fs::read_to_string(place.data_dir().join("config.json")).ok();
                assert_eq!(saved.as_deref(), step["saved"].as_str(), "saved: {step}");
                let env: Obj = ENV_NAMES
                    .iter()
                    .filter_map(|name| {
                        place
                            .env(name)
                            .map(|value| ((*name).to_owned(), Value::from(value)))
                    })
                    .collect();
                assert_eq!(Value::Object(env), step["env"], "env: {step}");
            }
            let _ = std::fs::remove_dir_all(place.data_dir());
        }
    }
}
