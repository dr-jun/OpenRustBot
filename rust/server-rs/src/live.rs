//! Live call settings and the requests a Live call route checks (`server/routes/live.ts`,
//! `server/live-settings.ts`, `server/live-config.ts`, `server/live-call.ts`, feature F28).
//!
//! What is ported is everything a Live route decides without a call: the bodies it takes, the
//! settings it shows and saves (`liveSettingsFor`, `saveLiveSettings`), and why a call does not
//! start (no key, a phone that was unpaired). A call itself is not ported: starting one with a key,
//! and anything a call through Azure, a custom endpoint, Fish Audio, Gemini or ElevenLabs would do,
//! is refused as not ported. No call ever runs here, so there is none to end, relay or show.

use serde_json::{Value, json};

use crate::js::{Obj, trim, utf16_len};
use crate::voice::{Loaded, VoicePlace, get_str, parse_live, read_config_file};

/// `LIVE_MODEL`.
const LIVE_MODEL: &str = "gpt-live-1";
/// `MAX_SDP_BYTES`.
const MAX_SDP_BYTES: usize = 64 * 1024;
const NOWHERE: &str = "nowhere";

pub const LIVE_NEEDS_KEY: &str =
    "Live calls use your own OpenAI key. Add it in Settings → AI → Other services.";
const LIVE_NEEDS_AZURE: &str = "Live calls through Azure OpenAI need the resource endpoint, the GPT-Live deployment name and its key. Add them in Call settings.";
const LIVE_NEEDS_FISH: &str = "Live calls through Fish Audio use your Fish Audio API key. Add it in Settings → AI → Other services.";
const LIVE_NEEDS_GEMINI: &str =
    "Live calls through Gemini use your Gemini API key. Add it in Settings → AI → Other services.";
const LIVE_NEEDS_CUSTOM: &str = "Live calls through a custom endpoint need its address and its own key. Add them in Call settings.";
const LIVE_NEEDS_ELEVENLABS: &str = "Live calls through ElevenLabs use your ElevenLabs API key. Add it in Settings → AI → Other services.";

/// `AZURE_HOST_SUFFIXES`.
const AZURE_HOST_SUFFIXES: &[&str] = &[
    ".openai.azure.com",
    ".services.ai.azure.com",
    ".cognitiveservices.azure.com",
    ".openai.azure.us",
    ".openai.azure.cn",
    ".azure-api.net",
];

/// `GEMINI_LIVE_VOICE_OPTIONS` ids.
const GEMINI_LIVE_VOICES: &[&str] = &[
    "Puck", "Charon", "Kore", "Fenrir", "Aoede", "Leda", "Orus", "Zephyr",
];

const PROVIDERS: &[&str] = &["openai", "azure", "fish", "gemini", "elevenlabs", "custom"];

/// `/^[\w-]{1,max}$/` and its relatives: every character one of `allowed`'s.
fn all_of(text: &str, min: usize, max: usize, allowed: impl Fn(u8) -> bool) -> bool {
    (min..=max).contains(&text.len()) && text.bytes().all(allowed)
}

fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// `/^[A-Za-z0-9][\w.-]{0,63}$/`.
fn azure_deployment_name(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && all_of(name, 1, 64, |b| word(b) || b == b'.' || b == b'-')
}

/// `/^[A-Za-z0-9][\w.:/-]{0,63}$/`.
fn custom_model_name(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && all_of(name, 1, 64, |b| {
            word(b) || matches!(b, b'.' | b':' | b'/' | b'-')
        })
}

/// `new URL(raw?.trim() ?? "")`.
fn parse_url(raw: Option<&str>) -> Option<url::Url> {
    url::Url::parse(trim(raw.unwrap_or(""))).ok()
}

/// `url.host`: the host and a port that is not the scheme's own.
fn url_host(url: &url::Url) -> String {
    let host = url.host_str().unwrap_or("");
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
}

/// `azureOpenAiRoot(raw) !== null` (`server/live-call.ts:73-86`).
fn azure_root(raw: Option<&str>) -> bool {
    let Some(url) = parse_url(raw) else {
        return false;
    };
    let host = url.host_str().unwrap_or("").to_lowercase();
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some_and(|p| !p.is_empty())
    {
        return false;
    }
    AZURE_HOST_SUFFIXES
        .iter()
        .any(|suffix| host.ends_with(suffix) && utf16_len(&host) > suffix.len())
}

/// `azureLiveDeployment(raw)`.
fn azure_deployment(raw: Option<&str>) -> Option<String> {
    let name = Some(trim(raw.unwrap_or("")))
        .filter(|name| !name.is_empty())
        .unwrap_or(LIVE_MODEL);
    azure_deployment_name(name).then(|| name.to_owned())
}

/// `customLiveApiBase(raw) !== null` (`server/live-call.ts:101-113`).
fn custom_base(raw: Option<&str>) -> bool {
    let Some(url) = parse_url(raw) else {
        return false;
    };
    if !url.username().is_empty()
        || url.password().is_some_and(|p| !p.is_empty())
        || url.query().is_some_and(|q| !q.is_empty())
        || url.fragment().is_some_and(|f| !f.is_empty())
    {
        return false;
    }
    let hostname = url.host_str().unwrap_or("");
    let loopback = matches!(hostname, "127.0.0.1" | "localhost" | "[::1]");
    url.scheme() == "https" || (url.scheme() == "http" && loopback)
}

/// `customLiveModel(raw)`.
fn custom_model(raw: Option<&str>) -> Option<String> {
    let name = Some(trim(raw.unwrap_or("")))
        .filter(|name| !name.is_empty())
        .unwrap_or(LIVE_MODEL);
    custom_model_name(name).then(|| name.to_owned())
}

/// `liveKeyTarget(live)` (`server/live-config.ts:49-57`): where a key saved now may go.
pub(crate) fn live_key_target(live: &Obj) -> Option<String> {
    let provider = get_str(live, "provider");
    let endpoint = match provider {
        Some("azure") => get_str(live, "azureEndpoint"),
        Some("custom") => get_str(live, "customEndpoint"),
        _ => return Some("openai".to_owned()),
    };
    let host = url_host(&parse_url(endpoint)?).to_lowercase();
    (!host.is_empty()).then(|| format!("{}:{host}", provider.unwrap_or("")))
}

/// `usableLiveKey(live)`.
pub(crate) fn usable_live_key(live: &Obj) -> Option<String> {
    let key = trim(get_str(live, "key").unwrap_or(""));
    let target = live_key_target(live)?;
    (!key.is_empty() && get_str(live, "keyFor").unwrap_or("openai") == target)
        .then(|| key.to_owned())
}

/// `liveConfigWithEnv(live)` (`server/live-config.ts:79-103`).
pub(crate) fn live_config_with_env(live: Obj, place: &VoicePlace) -> Obj {
    let mut next = live;
    let env_key = place.env("OMB_OPENAI_LIVE_KEY");
    if let Some(env_key) = env_key {
        let saved = trim(get_str(&next, "key").unwrap_or(""));
        if !saved.is_empty() && saved != trim(env_key) {
            next.shift_remove("keyFor");
        }
        next.insert("key".into(), Value::from(env_key));
    }
    let provider = place
        .env("OMB_LIVE_PROVIDER")
        .map(|provider| trim(provider).to_lowercase());
    if let Some(provider) = provider.as_deref().filter(|p| PROVIDERS.contains(p)) {
        next.insert("provider".into(), Value::from(provider));
    }
    for (env, key) in [
        ("OMB_AZURE_OPENAI_LIVE_ENDPOINT", "azureEndpoint"),
        ("OMB_AZURE_OPENAI_LIVE_DEPLOYMENT", "azureDeployment"),
        ("OMB_CUSTOM_LIVE_ENDPOINT", "customEndpoint"),
        ("OMB_CUSTOM_LIVE_MODEL", "customModel"),
    ] {
        if let Some(value) = place.env(env) {
            next.insert(key.into(), Value::from(trim(value)));
        }
    }
    if let Some(agent) = place
        .env("OMB_FISH_LIVE_AGENT_ID")
        .map(trim)
        .filter(|agent| !agent.is_empty())
    {
        next.insert("fishAgentId".into(), Value::from(agent));
        next.shift_remove("fishAgentFor");
        next.shift_remove("fishAgentLanguage");
    }
    let env_endpoint = match provider.as_deref() {
        Some("azure") => place.env("OMB_AZURE_OPENAI_LIVE_ENDPOINT"),
        Some("custom") => place.env("OMB_CUSTOM_LIVE_ENDPOINT"),
        _ => None,
    };
    if env_key.is_some_and(|key| !trim(key).is_empty())
        && env_endpoint.is_some_and(|endpoint| !trim(endpoint).is_empty())
        && !next.contains_key("keyFor")
    {
        let target = live_key_target(&next).unwrap_or_else(|| NOWHERE.to_owned());
        next.insert("keyFor".into(), Value::from(target));
    }
    next
}

/// `liveCallKey(cfg)` (`server/live-settings.ts:17-37`): the key a call would use and where it is from.
fn live_call_key(place: &VoicePlace, cfg: &Loaded) -> Option<(String, &'static str)> {
    let trimmed = |value: Option<&str>| Some(trim(value?).to_owned()).filter(|v| !v.is_empty());
    match get_str(&cfg.live, "provider") {
        Some("fish") => trimmed(get_str(&cfg.tts, "fishKey")).map(|key| (key, "fishAudio")),
        Some("gemini") => trimmed(get_str(&cfg.tts, "geminiKey")).map(|key| (key, "gemini")),
        Some("elevenlabs") => {
            let own = trimmed(get_str(&cfg.tts, "key"));
            place
                .credential(own.as_deref())
                .filter(|credential| !credential.included)
                .map(|credential| (credential.token, "elevenlabs"))
        }
        provider => {
            if let Some(key) = usable_live_key(&cfg.live) {
                return Some((key, "live"));
            }
            if matches!(provider, Some("azure" | "custom")) {
                return None;
            }
            trimmed(cfg.openai_key.as_deref()).map(|key| (key, "openai"))
        }
    }
}

/// `liveCallEndpoint(cfg) !== null`: only an Azure or custom endpoint can be missing or not valid.
fn live_call_endpoint(cfg: &Loaded) -> bool {
    match get_str(&cfg.live, "provider") {
        Some("azure") => {
            azure_root(get_str(&cfg.live, "azureEndpoint"))
                && azure_deployment(get_str(&cfg.live, "azureDeployment")).is_some()
        }
        Some("custom") => {
            custom_base(get_str(&cfg.live, "customEndpoint"))
                && custom_model(get_str(&cfg.live, "customModel")).is_some()
        }
        _ => true,
    }
}

/// `liveSetupProblem(cfg)`.
pub(crate) fn live_setup_problem(place: &VoicePlace, cfg: &Loaded) -> Option<&'static str> {
    let missing = match get_str(&cfg.live, "provider") {
        Some("azure") => LIVE_NEEDS_AZURE,
        Some("fish") => LIVE_NEEDS_FISH,
        Some("gemini") => LIVE_NEEDS_GEMINI,
        Some("elevenlabs") => LIVE_NEEDS_ELEVENLABS,
        Some("custom") => LIVE_NEEDS_CUSTOM,
        _ => LIVE_NEEDS_KEY,
    };
    if live_call_key(place, cfg).is_none() || !live_call_endpoint(cfg) {
        return Some(missing);
    }
    None
}

/// Whether a call here goes through a provider whose start is limited to an admin or the owner, or
/// relayed (`limited` in `LiveCallController.start`).
pub(crate) fn limited_provider(cfg: &Loaded) -> Option<&str> {
    get_str(&cfg.live, "provider").filter(|provider| *provider != "openai")
}

/// Whether a key would start a call (`settings.key` after `liveCallKey`).
pub(crate) fn has_call_key(place: &VoicePlace, cfg: &Loaded) -> bool {
    live_call_key(place, cfg).is_some()
}

/// `liveSettingsFor(cfg)` (`server/live-settings.ts:72-88`).
pub(crate) fn live_settings_for(place: &VoicePlace, cfg: &Loaded) -> Value {
    let live = &cfg.live;
    let mut out = Obj::new();
    out.insert(
        "configured".into(),
        Value::Bool(live_setup_problem(place, cfg).is_none()),
    );
    if let Some((_, source)) = live_call_key(place, cfg) {
        out.insert("keySource".into(), Value::from(source));
    }
    if let Some(provider) = get_str(live, "provider")
        .filter(|p| matches!(*p, "azure" | "fish" | "gemini" | "elevenlabs" | "custom"))
    {
        out.insert("provider".into(), Value::from(provider));
    }
    for key in [
        "azureEndpoint",
        "azureDeployment",
        "customEndpoint",
        "customModel",
    ] {
        if let Some(value) = get_str(live, key).filter(|v| !v.is_empty()) {
            out.insert(key.into(), Value::from(value));
        }
    }
    out.insert(
        "voice".into(),
        live.get("voice")
            .cloned()
            .unwrap_or_else(|| Value::from("")),
    );
    if let Some(voice) = get_str(live, "geminiVoice").filter(|v| !v.is_empty()) {
        out.insert("geminiVoice".into(), Value::from(voice));
    }
    out.insert(
        "readTypedReplies".into(),
        live.get("readTypedReplies")
            .cloned()
            .unwrap_or(Value::Bool(true)),
    );
    let minutes = live
        .get("idleMinutes")
        .and_then(Value::as_f64)
        .filter(|m| m.fract() == 0.0 && (1.0..=60.0).contains(m))
        .unwrap_or(5.0);
    out.insert("idleMinutes".into(), crate::js_text::number_value(minutes));
    Value::Object(out)
}

/// `liveSettingsForClient(settings)` (`server/live-settings.ts:70-72`).
pub(crate) fn live_settings_for_client(settings: &Value) -> Value {
    let Some(map) = settings.as_object() else {
        return settings.clone();
    };
    let mut out = Obj::new();
    for (k, v) in map {
        if matches!(
            k.as_str(),
            "azureEndpoint" | "azureDeployment" | "customEndpoint" | "customModel"
        ) {
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    Value::Object(out)
}

const LIVE_KEY_NEEDS_ENDPOINT: &str =
    "Save the Azure endpoint first: a Live key works only with the endpoint it was saved for.";
const LIVE_KEY_NEEDS_CUSTOM_ENDPOINT: &str =
    "Save the custom endpoint first: a Live key works only with the endpoint it was saved for.";

/// `liveSavePatch(current, patch)` (`server/live-config.ts:69-77`): binds a new key to its target
/// host and forgets an old key when the provider or endpoint changes.
pub(crate) fn live_save_patch(current: Option<&Obj>, patch: Obj) -> Result<Obj, &'static str> {
    let cur = current.cloned().unwrap_or_default();
    let mut asked = patch;
    asked.shift_remove("keyFor");
    let mut combined = cur.clone();
    for (k, v) in &asked {
        combined.insert(k.clone(), v.clone());
    }
    let target = live_key_target(&combined);
    let current_target = live_key_target(&cur);
    if let Some(key_val) = get_str(&asked, "key").map(trim)
        && !key_val.is_empty()
    {
        let Some(target) = target else {
            return Err(if get_str(&combined, "provider") == Some("custom") {
                LIVE_KEY_NEEDS_CUSTOM_ENDPOINT
            } else {
                LIVE_KEY_NEEDS_ENDPOINT
            });
        };
        asked.insert("keyFor".into(), Value::from(target));
        return Ok(asked);
    }
    if asked.contains_key("key") || target != current_target {
        asked.insert("key".into(), Value::from(""));
        asked.insert("keyFor".into(), Value::from(NOWHERE));
    }
    Ok(asked)
}

/// A plain object (`z.object` refuses anything else).
fn object(body: Option<&Value>) -> Option<&Obj> {
    body.and_then(Value::as_object)
}

/// `.strict()`: no key outside `known`.
fn only(body: &Obj, known: &[&str]) -> bool {
    body.keys().all(|key| known.contains(&key.as_str()))
}

/// `z.string().regex(/^[\w-]{1,120}$/)`.
fn route_id(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|id| all_of(id, 1, 120, |b| word(b) || b == b'-'))
}

/// A Live call request's body (`sessionBody`).
pub(crate) struct SessionRequest {
    pub bot_id: String,
    pub thread_id: Option<String>,
    pub sdp: Option<String>,
}

/// `sessionBody.safeParse(body)`.
pub(crate) fn parse_session(body: Option<&Value>) -> Option<SessionRequest> {
    let body = object(body)?;
    if !only(body, &["botId", "threadId", "sdp", "client"]) {
        return None;
    }
    let bot_id = body.get("botId").filter(|id| route_id(id))?;
    let thread_id = match body.get("threadId") {
        None => None,
        Some(id) => Some(route_id(id).then(|| id.as_str().unwrap_or("").to_owned())?),
    };
    let sdp = match body.get("sdp") {
        None => None,
        Some(sdp) => {
            let sdp = sdp.as_str()?;
            if sdp.is_empty() || sdp.len() > MAX_SDP_BYTES {
                return None;
            }
            Some(sdp.to_owned())
        }
    };
    let client = body.get("client")?.as_str()?;
    if !matches!(client, "desktop" | "web" | "ios" | "android") {
        return None;
    }
    Some(SessionRequest {
        bot_id: bot_id.as_str().unwrap_or("").to_owned(),
        thread_id,
        sdp,
    })
}

/// `endBody.safeParse(body)`.
pub(crate) fn end_valid(body: Option<&Value>) -> bool {
    object(body).is_some_and(|body| {
        only(body, &["callId"])
            && body
                .get("callId")
                .and_then(Value::as_str)
                .is_some_and(|id| (1..=120).contains(&utf16_len(id)))
    })
}

/// `relayMs`: a number from 0 to a day.
fn relay_ms(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_f64)
        .is_some_and(|ms| (0.0..=86_400_000.0).contains(&ms))
}

fn text_between(value: Option<&Value>, min: usize, max: usize) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| (min..=max).contains(&utf16_len(text)))
}

/// One of `relayEvent`'s strict shapes.
fn relay_event(event: &Value) -> bool {
    let Some(event) = event.as_object() else {
        return false;
    };
    let text = |key: &str| event.get(key).and_then(Value::as_str);
    match text("type") {
        Some("connected") => only(event, &["type"]),
        Some("heard") => {
            only(event, &["type", "text", "startMs", "endMs"])
                && text_between(event.get("text"), 1, 2_000)
                && relay_ms(event.get("startMs"))
                && relay_ms(event.get("endMs"))
        }
        Some("spoke") => {
            only(event, &["type", "startMs", "endMs"])
                && relay_ms(event.get("startMs"))
                && relay_ms(event.get("endMs"))
        }
        Some("delegate") => {
            only(event, &["type", "id", "atMs"])
                && text("id").is_some_and(|id| {
                    all_of(id, 1, 120, |b| word(b) || matches!(b, b'.' | b':' | b'-'))
                })
                && relay_ms(event.get("atMs"))
        }
        Some("ended") => {
            only(event, &["type", "reason"])
                && text("reason").is_some_and(|reason| {
                    all_of(reason, 0, 40, |b| b.is_ascii_lowercase() || b == b'_')
                })
        }
        Some("error") => {
            only(event, &["type", "code"])
                && text("code").is_some_and(|code| {
                    all_of(code, 1, 40, |b| word(b) || matches!(b, b'.' | b'-'))
                })
        }
        _ => false,
    }
}

/// `relayBody.safeParse(body).success`.
pub(crate) fn relay_valid(body: Option<&Value>) -> bool {
    let Some(body) = object(body) else {
        return false;
    };
    only(body, &["sessionId", "token", "events", "from", "wait"])
        && text_between(body.get("sessionId"), 1, 200)
        && text_between(body.get("token"), 1, 200)
        && body.get("events").is_none_or(|events| {
            events
                .as_array()
                .is_some_and(|events| events.len() <= 20 && events.iter().all(relay_event))
        })
        && body.get("from").is_none_or(|from| {
            from.as_f64()
                .is_some_and(|n| n.fract() == 0.0 && (0.0..=1_000_000.0).contains(&n))
        })
        && body.get("wait").is_none_or(Value::is_boolean)
}

/// Why `PATCH /api/live/settings` refuses a body (`settingsBody`, the first field whose check fails).
pub(crate) fn parse_settings(body: Option<&Value>) -> Result<Obj, &'static str> {
    const NOT_VALID: &str = "Those Live settings are not valid.";
    let body = object(body).ok_or(NOT_VALID)?;
    let mut out = Obj::new();
    let text = |key: &str, max: usize, ok: &dyn Fn(&str) -> bool| -> Option<Option<String>> {
        match body.get(key) {
            None => Some(None),
            Some(value) => {
                let value = trim(value.as_str()?);
                (utf16_len(value) <= max && ok(value)).then(|| Some(value.to_owned()))
            }
        }
    };
    let mut keep = |key: &str, value: Option<String>| {
        if let Some(value) = value {
            out.insert(key.into(), Value::from(value));
        }
    };
    match body.get("provider") {
        None => {}
        Some(provider) => {
            let provider = provider
                .as_str()
                .filter(|p| PROVIDERS.contains(p))
                .ok_or(NOT_VALID)?;
            keep("provider", Some(provider.to_owned()));
        }
    }
    let azure_endpoint = text("azureEndpoint", 300, &|url| url.is_empty() || azure_root(Some(url)))
        .ok_or("The Azure endpoint must be the https address of an Azure OpenAI resource, like https://my-resource.openai.azure.com.")?;
    keep("azureEndpoint", azure_endpoint);
    let azure_name = text("azureDeployment", 64, &|name| {
        name.is_empty() || azure_deployment(Some(name)).as_deref() == Some(name)
    })
    .ok_or(
        "The Azure deployment name may use letters, digits, '-', '_' and '.', up to 64 characters.",
    )?;
    keep("azureDeployment", azure_name);
    let custom_endpoint = text("customEndpoint", 300, &|url| url.is_empty() || custom_base(Some(url)))
        .ok_or("The custom endpoint must be an https address, like https://gateway.example.com/v1, or http only on this computer (127.0.0.1 or localhost).")?;
    keep("customEndpoint", custom_endpoint);
    let model = text("customModel", 64, &|name| {
        name.is_empty() || custom_model(Some(name)).as_deref() == Some(name)
    })
    .ok_or("The model may use letters, digits, '-', '_', '.', ':' and '/', up to 64 characters.")?;
    keep("customModel", model);
    let voice = text("voice", 40, &|voice| {
        voice.bytes().all(|b| b.is_ascii_lowercase())
    })
    .ok_or(NOT_VALID)?;
    keep("voice", voice);
    let gemini_voice = text("geminiVoice", usize::MAX, &|name| {
        name.is_empty() || GEMINI_LIVE_VOICES.contains(&name)
    })
    .ok_or(NOT_VALID)?;
    keep("geminiVoice", gemini_voice);
    if let Some(value) = body.get("readTypedReplies") {
        out.insert(
            "readTypedReplies".into(),
            Value::Bool(value.as_bool().ok_or(NOT_VALID)?),
        );
    }
    if let Some(value) = body.get("idleMinutes") {
        let minutes = value
            .as_f64()
            .filter(|m| m.fract() == 0.0 && (1.0..=60.0).contains(m))
            .ok_or(NOT_VALID)?;
        out.insert("idleMinutes".into(), crate::js_text::number_value(minutes));
    }
    if !only(
        body,
        &[
            "provider",
            "azureEndpoint",
            "azureDeployment",
            "customEndpoint",
            "customModel",
            "voice",
            "geminiVoice",
            "readTypedReplies",
            "idleMinutes",
        ],
    ) {
        return Err(NOT_VALID);
    }
    Ok(out)
}

/// A key of a JSON object that `JSON.stringify` writes first: an array index.
pub(crate) fn has_index_keys(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, item)| {
            (key == "0"
                || (!key.starts_with('0')
                    && !key.is_empty()
                    && key.len() <= 10
                    && key.bytes().all(|b| b.is_ascii_digit())
                    && key.parse::<u64>().is_ok_and(|n| n < 4_294_967_295)))
                || has_index_keys(item)
        }),
        Value::Array(items) => items.iter().any(has_index_keys),
        _ => false,
    }
}

/// `saveLiveSettings(cfg, patch)` (`server/live-settings.ts:56-60`): `config.json` gets the change
/// (and a dated copy of what it held), and the environment follows it. `Err` names what is not ported.
pub(crate) fn save_live_settings(
    place: &mut VoicePlace,
    current: &Obj,
    patch: Obj,
) -> Result<(), String> {
    // `liveSavePatch`: a change of where calls go forgets the saved key.
    let mut combined = current.clone();
    for (key, value) in &patch {
        combined.insert(key.clone(), value.clone());
    }
    let mut live = patch;
    if live_key_target(&combined) != live_key_target(current) {
        live.insert("key".into(), Value::from(""));
        live.insert("keyFor".into(), Value::from(NOWHERE));
    }
    // `liveConfigSchema.parse`: its order.
    let section = parse_live(Some(&Value::Object(live.clone())))
        .ok_or_else(|| "Live settings the config schema refuses".to_owned())?;
    let file = read_config_file(place.data_dir())?;
    if !file.missing && file.disk.is_none() {
        return Err("saving to a config.json that is not a settings file".to_owned());
    }
    let mut disk = file.disk.unwrap_or_default();
    for unported in ["browserProfiles", "imageGen"] {
        if disk.contains_key(unported) {
            return Err(format!(
                "saving a config.json that has {unported}, which a save rewrites"
            ));
        }
    }
    for keyed in ["xai", "openrouter"] {
        let well_formed = match disk.get(keyed) {
            None | Some(Value::Null) => true,
            Some(Value::Object(section)) => section.get("key").is_none_or(Value::is_string),
            Some(_) => false,
        };
        if !well_formed {
            return Err(format!(
                "saving a config.json whose {keyed} section is not well formed"
            ));
        }
    }
    let whole = Value::Object(disk.clone());
    if has_index_keys(&whole) {
        return Err("saving a config.json with a key that is a number".to_owned());
    }
    let mut merged = disk
        .get("live")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (key, value) in section {
        merged.insert(key, value);
    }
    disk.insert("live".into(), Value::Object(merged));
    let path = place.data_dir().join("config.json");
    std::fs::create_dir_all(place.data_dir()).map_err(|error| error.to_string())?;
    if let Some(text) = &file.text {
        crate::config::write_config_backup(&path, text).map_err(|error| {
            format!("a config.json whose dated copy could not be kept ({error})")
        })?;
    }
    crate::store::write_atomic(
        &path,
        &crate::js::stringify_pretty_raw(&Value::Object(disk)),
    )?;
    // `syncCredentialEnv({ live })`.
    for (key, env) in [
        ("key", "OMB_OPENAI_LIVE_KEY"),
        ("provider", "OMB_LIVE_PROVIDER"),
        ("azureEndpoint", "OMB_AZURE_OPENAI_LIVE_ENDPOINT"),
        ("azureDeployment", "OMB_AZURE_OPENAI_LIVE_DEPLOYMENT"),
        ("customEndpoint", "OMB_CUSTOM_LIVE_ENDPOINT"),
        ("customModel", "OMB_CUSTOM_LIVE_MODEL"),
    ] {
        if let Some(value) = get_str(&live, key) {
            place.set_env(env, Some(value).filter(|value| !value.is_empty()));
        }
    }
    Ok(())
}

/// The refusal of a call that cannot start here, as `LiveCallController.start` words it.
pub(crate) fn needs_key(problem: Option<&str>) -> Value {
    json!({ "error": problem.unwrap_or(LIVE_NEEDS_KEY), "needsKey": true })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_checked_as_the_original_checks_them() {
        assert!(azure_root(Some(
            " https://my-res.openai.azure.com/openai/v1 "
        )));
        assert!(!azure_root(Some("http://my-res.openai.azure.com")));
        assert!(!azure_root(Some("https://openai.azure.com")));
        assert!(!azure_root(Some("https://u:p@my-res.openai.azure.com")));
        assert!(custom_base(Some("https://gateway.example.com/v1")));
        assert!(custom_base(Some("http://127.0.0.1:8080")));
        assert!(custom_base(Some("http://[::1]:8080")));
        assert!(!custom_base(Some("http://example.com")));
        assert!(!custom_base(Some("https://example.com/?a=1")));
        assert!(azure_deployment_name("gpt-live-1"));
        assert!(!azure_deployment_name("-x"));
        assert!(custom_model_name("org/model:1"));
        let live = crate::js::obj(
            json!({ "provider": "azure", "azureEndpoint": "https://A.openai.azure.com:444/x" }),
        );
        assert_eq!(
            live_key_target(&live).as_deref(),
            Some("azure:a.openai.azure.com:444")
        );
    }

    #[test]
    fn settings_bodies_name_the_first_field_that_fails() {
        assert_eq!(
            parse_settings(Some(&json!([1]))),
            Err("Those Live settings are not valid.")
        );
        assert_eq!(
            parse_settings(Some(&json!({ "foo": 1, "azureEndpoint": "http://x" }))).err(),
            Some(
                "The Azure endpoint must be the https address of an Azure OpenAI resource, like https://my-resource.openai.azure.com."
            )
        );
        assert_eq!(
            parse_settings(Some(&json!({ "voice": "A", "customModel": "-" }))).err(),
            Some(
                "The model may use letters, digits, '-', '_', '.', ':' and '/', up to 64 characters."
            )
        );
        assert_eq!(
            parse_settings(Some(
                &json!({ "idleMinutes": 5, "voice": " marin ", "provider": "fish" })
            )),
            Ok(crate::js::obj(
                json!({ "provider": "fish", "voice": "marin", "idleMinutes": 5 })
            ))
        );
    }

    #[test]
    fn recorded_bodies_replay() {
        let cases: Value =
            serde_json::from_str(include_str!("../tests/data/live-bodies-cases.json"))
                .expect("recorded cases");
        let cases = cases["cases"].as_array().expect("cases");
        assert!(cases.len() > 1000);
        for case in cases {
            let body = case.get("body");
            let status = case["status"].as_u64().expect("status");
            match case["route"].as_str().expect("route") {
                "/api/live/session" => {
                    assert_eq!(parse_session(body).is_some(), status == 404, "{case}");
                }
                "/api/live/call/end" => assert_eq!(end_valid(body), status == 404, "{case}"),
                "/api/live/relay" => assert_eq!(relay_valid(body), status == 404, "{case}"),
                "/api/live/settings" => match parse_settings(body) {
                    Ok(patch) if patch.is_empty() => {
                        assert_eq!(case["error"], "nothing to save", "{case}");
                    }
                    Ok(patch) => {
                        assert_eq!(status, 200, "{case}");
                        assert_eq!(Value::Object(patch), case["patch"], "{case}");
                    }
                    Err(error) => {
                        assert_eq!(status, 400, "{case}");
                        assert_eq!(case["error"], error, "{case}");
                    }
                },
                other => panic!("unknown route {other}"),
            }
        }
    }
}
