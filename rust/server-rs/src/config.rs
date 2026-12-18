//! What the store and the turn runtime read from `config.json` and the environment.
//!
//! Ported exactly: the `instances` a place configures, as far as a `claudeAgent` instance and its CLI
//! path. Ported as far as the plain case goes, and said so here rather than guessed at:
//!
//! - **The model a new bot starts with.** The original asks its engine registry
//!   (`selectDefaultModelSelection` over what each engine reports). Here it is the saved
//!   `defaultModelSelection`, else the first `claudeAgent` instance with the model that adapter
//!   defaults to in v0.1.177 (`claude-sonnet-5`, as recorded from the original).
//! - **The language a new bot greets in.** The original settles it per person and place
//!   (`personLanguages.forPlace`). Here it is `config.json`'s `language` when that names a language
//!   the greetings are written in, else English.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::claude::ClaudeInstance;
use crate::js::{Obj, obj};

/// The model a `claudeAgent` instance runs when nothing chose one (v0.1.177).
const CLAUDE_AGENT_DEFAULT_MODEL: &str = "claude-sonnet-5";

/// `DEFAULT_CAPTURE_QUIET_MS` (`server/config.ts:626`): 2 minutes.
pub const DEFAULT_CAPTURE_QUIET_MS: u64 = 2 * 60_000;
/// Maximum allowed `memory.captureQuietMs` (`server/config.ts:384`): 24 hours.
const MAX_CAPTURE_QUIET_MS: u64 = 24 * 60 * 60_000;

/// The languages `server/initial-greeting.ts` is written in.
const GREETING_LANGUAGES: [&str; 7] = ["en", "es", "pt-br", "ko", "zh-tw", "zh", "it"];

pub struct Settings {
    pub data_dir: PathBuf,
    /// The engines that can run a turn here, by instance id.
    pub engines: HashMap<String, ClaudeInstance>,
    /// `{instanceId, model}` a new bot starts with.
    pub default_selection: Obj,
    pub language: String,
    /// `cfg.profile?.name`: who the place's person is, for a greeting.
    pub person: Option<String>,
    /// `cfg.profile?.email`: used by `selfHostedPersonName`.
    pub profile_email: Option<String>,
    /// `cfg.profile?.avatarUrl`: kept by attachment storage clear.
    pub profile_avatar_url: Option<String>,
    /// `attachmentsMaxBytes(env)` (`server/attachments.ts:30-35`).
    pub attachments_max_bytes: u64,
    /// `cfg.everyBotRules`: standing rules shared with every bot (`everyBotRulesPrompt`, B1-1).
    pub every_bot_rules: Option<String>,
    /// `skillAuthoringEnabled(cfg)`: `cfg.features?.skillAuthoring !== false` (`server/config.ts:600`).
    pub skill_authoring_enabled: bool,
    /// `skillsLibraryEnabled(cfg)`: `cfg.features?.skillsLibrary === true` (`server/skill-library.ts:16`).
    pub skills_library_enabled: bool,
    /// `claudeUserSkillsEnabled(cfg)`: `cfg.features?.claudeUserSkills === true` (`server/turn-settings.ts:8`).
    pub claude_user_skills_enabled: bool,
    /// `cfg.profile?.aboutMe ?? ""`.
    pub about_me: String,
    /// `captureQuietMs(cfg)`: `cfg.memory?.captureQuietMs ?? 120_000` (`server/config.ts:629`).
    pub capture_quiet_ms: u64,
    /// `tidyHour(cfg)`: `cfg.memory?.tidyHour ?? 3` (`server/config.ts:633`).
    pub tidy_hour: i64,
    /// `autoRecallEnabled(cfg)`: `cfg.features?.autoRecall !== false` (`server/config.ts:618`).
    pub auto_recall_enabled: bool,
    /// `builtInBrowserEnabled(cfg)`: `cfg.features?.browser !== false` (`server/config.ts:641`).
    pub built_in_browser_enabled: bool,
    /// `boat.boatConfigured(cfg)`: whether a Boat cloud-computer key/token is configured.
    pub boat_configured: bool,
    /// `cfg.computerName`: trimmed non-empty computer label for pairing responses.
    pub computer_name: Option<String>,
    /// `ownerLendingEnabled(cfg)`: `cfg.features?.sharedComputers !== false`.
    pub owner_lending_enabled: bool,
    /// Effective `live.provider` after `OMB_LIVE_PROVIDER` override, for `liveScopeRefusal`.
    pub live_provider: Option<String>,
    pub time_zone: jiff::tz::TimeZone,
    /// No `newBotDefaults` and no `newBots` are saved: a new bot starts from its name alone.
    pub plain_new_bots: bool,
    /// No cloud computer account, server or Local VM is set up (`box`, `vps`, `localVm`): a bot here has
    /// no computer of its own to take down with it.
    pub plain_computers: bool,
    /// `OMB_DISABLE_ANNOUNCEMENTS === "1"`: stops announcements & release notes on this server.
    pub announcements_disabled: bool,
    /// The environment the engines run in.
    pub env: HashMap<String, String>,
    /// The first thing `config.json` names that is not ported, if any: an engine other than
    /// `claudeAgent`, or a `claudeAgent` whose launch is not ported (`ClaudeInstance::launch_is_ported`).
    pub unported: Option<String>,
}

/// `movedFrom(dataDir) !== null` (`server/cloud-send-arrived.ts:23-29`).
fn has_valid_moved_from(data_dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(data_dir.join("moved-from.json")) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    let Some(obj) = value.as_object() else {
        return false;
    };
    let computer_ok = obj
        .get("computer")
        .and_then(Value::as_str)
        .is_some_and(|c| !auth_rs::js::trim(c).is_empty());
    let at_ok = obj
        .get("at")
        .and_then(Value::as_f64)
        .is_some_and(|n| n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0);
    computer_ok && at_ok
}

fn valid_live_provider(value: &str) -> Option<&'static str> {
    match value {
        "openai" => Some("openai"),
        "azure" => Some("azure"),
        "fish" => Some("fish"),
        "gemini" => Some("gemini"),
        "elevenlabs" => Some("elevenlabs"),
        "custom" => Some("custom"),
        _ => None,
    }
}

impl Settings {
    /// Reads `config.json` in `data_dir`. `env` is the environment the engines run in: the
    /// process's own, with whatever the launcher adds for an isolated place.
    pub fn load(data_dir: &Path, env: &HashMap<String, String>) -> Result<Self, String> {
        let config = match std::fs::read_to_string(data_dir.join("config.json")) {
            Ok(text) => serde_json::from_str::<Value>(&text)
                .map_err(|error| format!("config.json could not be read: {error}"))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(error) => return Err(format!("config.json could not be read: {error}")),
        };
        let mut engines = HashMap::new();
        let mut first_claude: Option<String> = None;
        let mut unported: Option<String> = None;
        if let Some(instances) = config.get("instances").and_then(Value::as_object) {
            for (id, instance) in instances {
                let driver = instance.get("driver").and_then(Value::as_str);
                if driver != Some("claudeAgent") {
                    unported.get_or_insert_with(|| {
                        format!(
                            "engine \"{id}\" ({}): only claudeAgent is ported",
                            driver.unwrap_or("no driver")
                        )
                    });
                    continue;
                }
                let cli = instance
                    .pointer("/config/cli")
                    .and_then(Value::as_str)
                    .map_or_else(|| PathBuf::from("claude"), PathBuf::from);
                first_claude.get_or_insert_with(|| id.clone());
                let engine = ClaudeInstance {
                    instance_id: id.clone(),
                    cli,
                    env: env.clone(),
                };
                if !engine.launch_is_ported() {
                    unported.get_or_insert_with(|| {
                        format!(
                            "engine \"{id}\" runs {}: what a real engine is given (system prompt, tools, hooks) is not ported",
                            engine.cli.display()
                        )
                    });
                }
                engines.insert(id.clone(), engine);
            }
        }
        let saved = config
            .get("defaultModelSelection")
            .and_then(Value::as_object)
            .filter(|saved| {
                saved.get("instanceId").is_some_and(Value::is_string)
                    && saved.get("model").is_some_and(Value::is_string)
            })
            .cloned();
        let default_selection = match (saved, first_claude) {
            (Some(saved), _) => saved,
            (None, Some(instance)) => obj(json!({
                "instanceId": instance,
                "model": CLAUDE_AGENT_DEFAULT_MODEL,
            })),
            // No engine can run here: a bot is still made, and a turn says which engine is missing.
            (None, None) => {
                obj(json!({ "instanceId": "claude", "model": CLAUDE_AGENT_DEFAULT_MODEL }))
            }
        };
        // The server's own lines (a notification's title, a notice) are ported in English only. The
        // original writes them in the place's language: the configured one, else the one every app
        // heard here shows (`person-languages.json`), else this computer's.
        let configured = config.get("language").and_then(Value::as_str);
        let computer = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|name| env.get(*name).filter(|value| !value.is_empty()));
        let english = |tag: &str| {
            let tag = tag.trim().to_lowercase();
            tag.is_empty()
                || tag == "c"
                || tag == "posix"
                || tag.starts_with("c.")
                || tag == "en"
                || tag.starts_with("en-")
                || tag.starts_with("en_")
                || tag.starts_with("en.")
        };
        if !configured.is_none_or(english) {
            unported.get_or_insert_with(|| {
                "a place whose language is not English: the server's own lines are ported in English only".to_owned()
            });
        } else if data_dir.join("person-languages.json").exists() {
            unported.get_or_insert_with(|| {
                "a place where an app has said its language (person-languages.json): which language a line is written in is not ported".to_owned()
            });
        } else if configured.is_none() && !computer.is_none_or(|locale| english(locale)) {
            unported.get_or_insert_with(|| {
                "a computer whose language is not English, with none configured: the server's own lines are ported in English only".to_owned()
            });
        }
        // Auth, domain, lending, and per-person naming settings that are not ported yet stay with
        // the original so a place relying on them keeps the original's exact behavior.
        if auth_rs::sign_in_enabled(&auth_rs::allow_list_from_config_json(&config, Some(env))) {
            unported.get_or_insert_with(|| {
                "a place with an email sign-in list (signIn / OMB_SIGNIN_EMAILS): email sign-in is not ported".to_owned()
            });
        } else if config
            .get("customDomain")
            .and_then(Value::as_str)
            .is_some_and(|domain| !auth_rs::js::trim(domain).is_empty())
        {
            unported.get_or_insert_with(|| {
                "a place with a custom domain (customDomain): custom domain serving is not ported"
                    .to_owned()
            });
        } else if config.pointer("/features/sharedComputers") == Some(&Value::Bool(true)) {
            unported.get_or_insert_with(|| {
                "a place with shared computers enabled (features.sharedComputers): shared computer lending is not ported".to_owned()
            });
        } else if has_valid_moved_from(data_dir) {
            unported.get_or_insert_with(|| {
                "a place moved from another computer (moved-from.json): shared computer lending is not ported".to_owned()
            });
        } else if data_dir.join("lent-computers.json").exists() {
            unported.get_or_insert_with(|| {
                "a place computers were lent to (lent-computers.json): shared computer lending is not ported".to_owned()
            });
        } else if data_dir.join("bot-link.json").exists() {
            unported.get_or_insert_with(|| {
                "a place linked to a Cloud or a computer (bot-link.json): the link between places is not ported".to_owned()
            });
        } else if crate::person_names::has_chosen_names(data_dir) {
            // A file with no name in it reads as none (`createPersonNames`): clearing a name writes one.
            unported.get_or_insert_with(|| {
                "a place where people named themselves (person-names.json): per-person naming is not ported".to_owned()
            });
        }
        let language = config
            .get("language")
            .and_then(Value::as_str)
            .map(str::to_lowercase)
            .filter(|language| GREETING_LANGUAGES.contains(&language.as_str()))
            .unwrap_or_else(|| "en".to_owned());
        let person = config
            .pointer("/profile/name")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|name| !name.trim().is_empty());
        let profile_email = config
            .pointer("/profile/email")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|email| !auth_rs::js::trim(email).is_empty());
        let profile_avatar_url = config
            .pointer("/profile/avatarUrl")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|url| !url.is_empty());
        let attachments_max_bytes = crate::attachments::attachments_max_bytes(env);
        let every_bot_rules = config
            .get("everyBotRules")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let skill_authoring_enabled =
            config.pointer("/features/skillAuthoring") != Some(&Value::Bool(false));
        let skills_library_enabled =
            config.pointer("/features/skillsLibrary") == Some(&Value::Bool(true));
        let claude_user_skills_enabled =
            config.pointer("/features/claudeUserSkills") == Some(&Value::Bool(true));
        let about_me = config
            .pointer("/profile/aboutMe")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let capture_quiet_ms = config
            .pointer("/memory/captureQuietMs")
            .and_then(Value::as_u64)
            .filter(|&ms| (1_000..=MAX_CAPTURE_QUIET_MS).contains(&ms))
            .unwrap_or(DEFAULT_CAPTURE_QUIET_MS);
        let tidy_hour = config
            .pointer("/memory/tidyHour")
            .and_then(Value::as_i64)
            .unwrap_or(3);
        let auto_recall_enabled =
            config.pointer("/features/autoRecall") != Some(&Value::Bool(false));
        let built_in_browser_enabled =
            config.pointer("/features/browser") != Some(&Value::Bool(false));
        let boat_configured = config
            .pointer("/box/apiKey")
            .and_then(Value::as_str)
            .is_some_and(|key| !auth_rs::js::trim(key).is_empty())
            || env
                .get("OMB_CLOUD_BOAT_TOKEN")
                .is_some_and(|token| !auth_rs::js::trim(token).is_empty());
        let computer_name = config
            .get("computerName")
            .and_then(Value::as_str)
            .map(|name| auth_rs::js::trim(name).to_owned())
            .filter(|name| !name.is_empty());
        let owner_lending_enabled =
            config.pointer("/features/sharedComputers") != Some(&Value::Bool(false));
        let mut live_provider = config
            .pointer("/live/provider")
            .and_then(Value::as_str)
            .and_then(valid_live_provider)
            .map(str::to_owned);
        if let Some(env_provider) = env
            .get("OMB_LIVE_PROVIDER")
            .map(|v| auth_rs::js::trim(v).to_lowercase())
            .as_deref()
            .and_then(valid_live_provider)
        {
            live_provider = Some(env_provider.to_owned());
        }
        // `TZ` names the zone as it does for the original's `Intl`; without it, the system's.
        let time_zone = env
            .get("TZ")
            .and_then(|zone| jiff::tz::TimeZone::get(zone).ok())
            .unwrap_or_else(jiff::tz::TimeZone::system);
        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            engines,
            default_selection,
            language,
            person,
            profile_email,
            profile_avatar_url,
            attachments_max_bytes,
            every_bot_rules,
            skill_authoring_enabled,
            skills_library_enabled,
            claude_user_skills_enabled,
            about_me,
            capture_quiet_ms,
            tidy_hour,
            auto_recall_enabled,
            built_in_browser_enabled,
            boat_configured,
            computer_name,
            owner_lending_enabled,
            live_provider,
            time_zone,
            plain_new_bots: config.get("newBotDefaults").is_none()
                && config.get("newBots").is_none(),
            plain_computers: ["box", "vps", "localVm"]
                .iter()
                .all(|key| config.get(*key).is_none())
                && !env.contains_key("OMB_CLOUD_BOAT_TOKEN"),
            announcements_disabled: env
                .get("OMB_DISABLE_ANNOUNCEMENTS")
                .is_some_and(|v| v == "1"),
            env: env.clone(),
            unported,
        })
    }
}

const CONFIG_BACKUP_PREFIX: &str = "config.json.bak.";
const CONFIG_BACKUP_KEEP: usize = 10;

fn parse_backup_order(name: &str) -> Option<(String, u64)> {
    let rest = name.strip_prefix(CONFIG_BACKUP_PREFIX)?;
    let (stamp_part, order) = match rest.split_once('-') {
        Some((date, tail)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => {
            match tail.split_once('-') {
                Some((time, suffix))
                    if time.len() == 6
                        && time.bytes().all(|b| b.is_ascii_digit())
                        && !suffix.is_empty()
                        && suffix.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    (format!("{date}-{time}"), suffix.parse::<u64>().ok()?)
                }
                None if tail.len() == 6 && tail.bytes().all(|b| b.is_ascii_digit()) => {
                    (format!("{date}-{tail}"), 0)
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    Some((stamp_part, order))
}

fn list_config_backups(dir: &Path) -> Vec<(String, String, u64)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, String, u64)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let (stamp, order) = parse_backup_order(&name)?;
            Some((name, stamp, order))
        })
        .collect();
    found.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
    found
}

pub(crate) fn write_config_backup(
    config_path: &Path,
    existing_text: &str,
) -> Result<String, String> {
    let dir = config_path.parent().unwrap_or_else(|| Path::new("."));
    let now = jiff::Timestamp::now().to_zoned(jiff::tz::TimeZone::UTC);
    let stamp = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        now.year(),
        now.month(),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
    );
    let base = format!("{CONFIG_BACKUP_PREFIX}{stamp}");
    let mut taken = 0u64;
    for (name, _, order) in list_config_backups(dir) {
        if name.starts_with(&base) {
            taken = taken.max(order + 1);
        }
    }
    for _ in 0..100 {
        let name = if taken == 0 {
            base.clone()
        } else {
            format!("{base}-{taken}")
        };
        taken += 1;
        let target = dir.join(&name);
        if target.exists() {
            continue;
        }
        crate::store::write_atomic(&target, existing_text)?;
        // Prune oldest backups beyond CONFIG_BACKUP_KEEP, never deleting the copy just written.
        let backups = list_config_backups(dir);
        let extra = backups.len().saturating_sub(CONFIG_BACKUP_KEEP);
        let mut removed = 0usize;
        for (candidate, _, _) in backups {
            if removed >= extra {
                break;
            }
            if candidate == name {
                continue;
            }
            if std::fs::remove_file(dir.join(&candidate)).is_ok() {
                removed += 1;
            }
        }
        return Ok(name);
    }
    Err(format!(
        "The settings file {} was left as it is because its dated copy could not be written, so nothing was saved.",
        config_path.display()
    ))
}

/// Reads the current `config.json` object from `data_dir` (returning `{}` if absent or unreadable).
pub fn read_live_config_json(data_dir: &Path) -> Value {
    match std::fs::read_to_string(data_dir.join("config.json")) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        Err(_) => json!({}),
    }
}

/// `captureQuietMs(cfg)` (`server/config.ts:629`).
pub fn capture_quiet_ms_from_config(config: &Value) -> u64 {
    config
        .pointer("/memory/captureQuietMs")
        .and_then(Value::as_u64)
        .filter(|&ms| (1_000..=MAX_CAPTURE_QUIET_MS).contains(&ms))
        .unwrap_or(DEFAULT_CAPTURE_QUIET_MS)
}

/// `tidyHour(cfg)` (`server/config.ts:633`).
pub fn tidy_hour_from_config(config: &Value) -> i64 {
    config
        .pointer("/memory/tidyHour")
        .and_then(Value::as_i64)
        .unwrap_or(3)
}

/// Port of `saveConfig({ profile: { ...cfg.profile, aboutMe } })` (`server/config.ts:876-999`):
/// reads `config.json`, writes a `0600` dated backup (`config.json.bak.YYYYMMDD-HHMMSS`, keeping
/// the newest 10), updates `profile.aboutMe`, and atomically writes `config.json` (`0600`).
pub fn save_config_about_me(data_dir: &Path, about_me: &str) -> Result<(), String> {
    let mut dir_builder = std::fs::DirBuilder::new();
    dir_builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir_builder.mode(0o700);
    }
    dir_builder
        .create(data_dir)
        .map_err(|err| format!("{}: {err}", data_dir.display()))?;
    let path = data_dir.join("config.json");
    let (mut disk, existing_text) = match std::fs::read_to_string(&path) {
        Ok(text) => {
            let parsed = serde_json::from_str::<Value>(&text).map_err(|_| {
                format!(
                    "The settings file {} was left as it is because it is not a settings file (it is not valid JSON), so nothing was saved.",
                    path.display()
                )
            })?;
            let Some(obj) = parsed.as_object().cloned() else {
                return Err(format!(
                    "The settings file {} was left as it is because it is not a settings file (it is not a JSON object), so nothing was saved.",
                    path.display()
                ));
            };
            (obj, Some(text))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Obj::new(), None),
        Err(err) => {
            return Err(format!(
                "The settings file {} was left as it is because it could not be read ({err}), so nothing was saved.",
                path.display()
            ));
        }
    };
    let mut profile = disk
        .get("profile")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    profile.insert("aboutMe".into(), Value::String(about_me.to_owned()));
    disk.insert("profile".into(), Value::Object(profile));
    if let Some(raw) = existing_text {
        write_config_backup(&path, &raw)?;
    }
    let serialized =
        serde_json::to_string_pretty(&Value::Object(disk)).map_err(|err| err.to_string())?;
    crate::store::write_atomic(&path, &serialized)
}

/// Updates or clears `customDomain` in `config.json` with backup and atomic save (`saveConfig({ customDomain })`).
pub fn save_config_custom_domain(data_dir: &Path, origin: &str) -> Result<(), String> {
    let mut dir_builder = std::fs::DirBuilder::new();
    dir_builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir_builder.mode(0o700);
    }
    dir_builder
        .create(data_dir)
        .map_err(|err| format!("{}: {err}", data_dir.display()))?;
    let path = data_dir.join("config.json");
    let (mut disk, existing_text) = match std::fs::read_to_string(&path) {
        Ok(text) => {
            let parsed = serde_json::from_str::<Value>(&text).map_err(|_| {
                format!(
                    "The settings file {} was left as it is because it is not a settings file (it is not valid JSON), so nothing was saved.",
                    path.display()
                )
            })?;
            let Some(obj) = parsed.as_object().cloned() else {
                return Err(format!(
                    "The settings file {} was left as it is because it is not a settings file (it is not a JSON object), so nothing was saved.",
                    path.display()
                ));
            };
            (obj, Some(text))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Obj::new(), None),
        Err(err) => {
            return Err(format!(
                "The settings file {} was left as it is because it could not be read ({err}), so nothing was saved.",
                path.display()
            ));
        }
    };
    if origin.is_empty() {
        disk.remove("customDomain");
    } else {
        disk.insert("customDomain".into(), Value::String(origin.to_owned()));
    }
    if let Some(raw) = existing_text {
        write_config_backup(&path, &raw)?;
    }
    let serialized =
        serde_json::to_string_pretty(&Value::Object(disk)).map_err(|err| err.to_string())?;
    crate::store::write_atomic(&path, &serialized)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(config: Option<&str>) -> Settings {
        let dir = std::env::temp_dir().join(format!("orb-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("a folder");
        if let Some(config) = config {
            std::fs::write(dir.join("config.json"), config).expect("config.json");
        }
        let env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
        let settings = Settings::load(&dir, &env).expect("settings");
        let _ = std::fs::remove_dir_all(&dir);
        settings
    }

    #[test]
    fn the_fixture_place_runs_its_claude_instance() {
        let settings = place(Some(
            r#"{"features":{"smartSetupChoices":false},"instances":{"claude":{"driver":"claudeAgent","displayName":"Verification fixture","config":{"cli":"/x/fake-claude-cli.ts"}},"other":{"driver":"codex"}}}"#,
        ));
        assert_eq!(settings.engines.len(), 1);
        assert_eq!(
            settings.engines["claude"].cli,
            PathBuf::from("/x/fake-claude-cli.ts")
        );
        assert_eq!(
            Value::Object(settings.default_selection),
            json!({ "instanceId": "claude", "model": "claude-sonnet-5" })
        );
        assert_eq!(settings.language, "en");
        assert_eq!(settings.person, None);
        // The other engine is not ported, and that is said.
        assert!(
            settings
                .unported
                .as_deref()
                .is_some_and(|why| why.contains("\"other\" (codex)"))
        );
        let fixture_only = place(Some(
            r#"{"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/x/fake-claude-cli.ts"}}}}"#,
        ));
        assert_eq!(fixture_only.unported, None);
        assert!(fixture_only.engines["claude"].launch_is_ported());
        // A place that speaks another language stays with the original: its lines are not ported.
        let korean = place(Some(
            r#"{"language":"ko","instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/x/fake-claude-cli.ts"}}}}"#,
        ));
        assert!(
            korean
                .unported
                .is_some_and(|why| why.contains("not English"))
        );
        let english = place(Some(
            r#"{"language":"en-GB","instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/x/fake-claude-cli.ts"}}}}"#,
        ));
        assert_eq!(english.unported, None);
    }

    #[test]
    fn saved_choices_win_and_a_place_without_config_still_opens() {
        let saved = place(Some(
            r#"{"language":"KO","profile":{"name":"Kang"},"defaultModelSelection":{"instanceId":"c2","model":"claude-opus-5-5"},"instances":{"c2":{"driver":"claudeAgent"}}}"#,
        ));
        assert_eq!(saved.language, "ko");
        assert_eq!(saved.person.as_deref(), Some("Kang"));
        assert_eq!(saved.default_selection["model"], json!("claude-opus-5-5"));
        assert_eq!(saved.engines["c2"].cli, PathBuf::from("claude"));
        // A real CLI: its launch is not ported.
        assert!(!saved.engines["c2"].launch_is_ported());
        assert!(saved.unported.is_some());

        let bare = place(None);
        assert!(bare.engines.is_empty());
        assert_eq!(bare.default_selection["instanceId"], json!("claude"));
        assert!(bare.owner_lending_enabled);
        assert_eq!(bare.computer_name, None);
        assert_eq!(bare.live_provider, None);
        assert_eq!(place(Some(r#"{"language":"tlh"}"#)).language, "en");
    }

    #[test]
    fn unported_auth_domain_lending_and_person_names_leave_place_to_original() {
        let base = r#"{"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/x/fake-claude-cli.ts"}}}}"#;
        assert_eq!(place(Some(base)).unported, None);

        let with_signin = place(Some(
            r#"{"signIn":{"admins":["a@example.com"]},"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/x/fake-claude-cli.ts"}}}}"#,
        ));
        assert!(
            with_signin
                .unported
                .as_deref()
                .is_some_and(|s| s.contains("sign-in"))
        );

        let with_domain = place(Some(
            r#"{"customDomain":"bot.example.com","instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/x/fake-claude-cli.ts"}}}}"#,
        ));
        assert!(
            with_domain
                .unported
                .as_deref()
                .is_some_and(|s| s.contains("custom domain"))
        );

        let with_shared = place(Some(
            r#"{"features":{"sharedComputers":true},"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/x/fake-claude-cli.ts"}}}}"#,
        ));
        assert!(
            with_shared
                .unported
                .as_deref()
                .is_some_and(|s| s.contains("shared computers"))
        );

        let lending_off = place(Some(
            r#"{"computerName":"  Studio Mac  ","features":{"sharedComputers":false},"live":{"provider":"azure"},"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/x/fake-claude-cli.ts"}}}}"#,
        ));
        assert_eq!(lending_off.unported, None);
        assert!(!lending_off.owner_lending_enabled);
        assert_eq!(lending_off.computer_name.as_deref(), Some("Studio Mac"));
        assert_eq!(lending_off.live_provider.as_deref(), Some("azure"));

        // Env sign-in list, moved-from.json, and person-names.json leave the place to original.
        let dir = std::env::temp_dir().join(format!("orb-config-extra-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), base).unwrap();
        let env_signin = HashMap::from([
            ("TZ".to_owned(), "UTC".to_owned()),
            (
                "OMB_SIGNIN_EMAILS".to_owned(),
                "boss@example.com".to_owned(),
            ),
        ]);
        assert!(
            Settings::load(&dir, &env_signin)
                .unwrap()
                .unported
                .is_some()
        );

        let plain_env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
        std::fs::write(
            dir.join("moved-from.json"),
            r#"{"computer":"My Mac","at":1700000000000}"#,
        )
        .unwrap();
        assert!(Settings::load(&dir, &plain_env).unwrap().unported.is_some());
        let _ = std::fs::remove_file(dir.join("moved-from.json"));

        // A record of lent computers, or a link between places, stays with the original (F35).
        for kept in ["lent-computers.json", "bot-link.json"] {
            std::fs::write(dir.join(kept), "{}").unwrap();
            assert!(
                Settings::load(&dir, &plain_env)
                    .unwrap()
                    .unported
                    .is_some_and(|why| why.contains(kept))
            );
            let _ = std::fs::remove_file(dir.join(kept));
        }
        assert_eq!(Settings::load(&dir, &plain_env).unwrap().unported, None);

        // A file holding no chosen name is no file at all; one holding a name leaves the place.
        std::fs::write(dir.join("person-names.json"), "{}").unwrap();
        assert!(Settings::load(&dir, &plain_env).unwrap().unported.is_none());
        std::fs::write(
            dir.join("person-names.json"),
            "{\n  \"v\": 1,\n  \"names\": {}\n}\n",
        )
        .unwrap();
        assert!(Settings::load(&dir, &plain_env).unwrap().unported.is_none());
        std::fs::write(
            dir.join("person-names.json"),
            r#"{"v":1,"names":{"device-1":" Sam "}}"#,
        )
        .unwrap();
        assert!(Settings::load(&dir, &plain_env).unwrap().unported.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
