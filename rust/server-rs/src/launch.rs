//! Tool-server-independent B2 Claude CLI launch helpers:
//! - CLI version parsing & flag floors (`server/drivers/claude.ts:198-239`, `server/drivers/acp/version-probe.ts`)
//! - `--autocompact` window clamping (`server/drivers/claude.ts:184-193`)
//! - `unusableBuiltIns` & `inheritsUserConfig` (`server/drivers/claude-unusable-tools.ts`, `claude.ts:140-142`)
//! - Turn environment shaping & credential/control-plane stripping (`server/drivers/claude.ts:111-136,1185`, `server/credential-env.ts`)
//! - `ENABLE_TOOL_SEARCH` resolution (`server/drivers/claude-tool-search.ts`)
//! - Non-hook `--settings` assembly (`claudeMdExcludes`, `env`, `readClaudeAuthSettings`, `botSettingsFor`, `withBotSettings`).
//!
//! Deliberately NOT included here (deferred to B2-1..B2-5 & B4): MCP server definitions (`--mcp-config`,
//! `--allowedTools`), `hooks` (`OMB_HOOK_URL`, `OMB_HOOK_TOKEN_FILE`), `OMB_ENGINE_TAG`, and prestart.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use crate::js::{Obj, trim};

/// `BASH_MAX_TIMEOUT_MS` (`server/system-prompt.ts:285`): 24 hours in milliseconds.
pub const BASH_MAX_TIMEOUT_MS: u64 = 24 * 60 * 60_000;

/// `DEFAULT_AUTOCOMPACT_TOKENS` (`server/drivers/claude.ts:193`).
const DEFAULT_AUTOCOMPACT_TOKENS: i64 = 200_000;

/// Maximum bytes read from a `.claude/settings*.json` or `.git` file (`1 MiB`).
const SETTINGS_MAX_BYTES: u64 = 1024 * 1024;

/// `BUILT_INS_NO_BOT_CAN_USE` (`server/drivers/claude-unusable-tools.ts:8`).
pub const BUILT_INS_NO_BOT_CAN_USE: &[&str] =
    &["Workflow", "ScheduleWakeup", "ReportFindings", "ListAgents"];

/// `CLAUDE_ACCOUNT_ENV_KEYS` (`server/drivers/claude.ts:75-88`).
pub const CLAUDE_ACCOUNT_ENV_KEYS: &[&str] = &[
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_OAUTH_SCOPES",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_CUSTOM_HEADERS",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

/// `WORKSPACE_CREDENTIAL_ENV` (`server/credential-env.ts:5-43`).
pub const WORKSPACE_CREDENTIAL_ENV: &[&str] = &[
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

/// `CONTROL_PLANE_ENV` (`server/credential-env.ts:46`).
pub const CONTROL_PLANE_ENV: &[&str] = &["OMB_LICENSE_KEY", "OMB_INSTALLATION_CREDENTIAL"];

/// `CONTROL_PLANE_ENV_PREFIX` (`server/credential-env.ts:47`).
pub const CONTROL_PLANE_ENV_PREFIX: &str = "OMB_CLOUD_";

pub type ClaudeCliVersion = (u32, u32, u32);

/// `CLAUDE_REPLAY_FLOOR` (`server/drivers/claude.ts:230`).
pub const CLAUDE_REPLAY_FLOOR: ClaudeCliVersion = (2, 1, 282);

/// `CLAUDE_FLAG_FLOORS` (`server/drivers/claude.ts:198-210`).
pub const CLAUDE_FLAG_FLOORS: &[(&str, ClaudeCliVersion)] = &[
    ("--strict-mcp-config", (1, 0, 60)),
    ("--setting-sources", (1, 0, 122)),
    ("--autocompact", (2, 1, 122)),
    ("--system-prompt-snapshot", (2, 1, 267)),
    ("--restricted", (2, 1, 257)),
    ("--fork-session", (2, 1, 0)),
    ("--no-session-persistence", (2, 1, 0)),
    ("--tools", (2, 1, 257)),
];

/// Cached result of probing a CLI binary with `--version` and `--help`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliProbe {
    pub version: Option<ClaudeCliVersion>,
    pub has_autocompact: Option<bool>,
}

/// `parseVersionTriple` (`server/drivers/acp/version-probe.ts:20-24`): first `(\d+)\.(\d+)\.(\d+)`.
pub fn parse_version_triple(value: &str) -> Option<ClaudeCliVersion> {
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start0 = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let end0 = i;
        if i >= bytes.len() || bytes[i] != b'.' {
            continue;
        }
        let dot1 = i;
        i += 1;
        let start1 = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let end1 = i;
        if start1 == end1 || i >= bytes.len() || bytes[i] != b'.' {
            i = dot1 + 1;
            continue;
        }
        let dot2 = i;
        i += 1;
        let start2 = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let end2 = i;
        if start2 == end2 {
            i = dot2 + 1;
            continue;
        }
        if let (Ok(a), Ok(b), Ok(c)) = (
            value[start0..end0].parse::<u32>(),
            value[start1..end1].parse::<u32>(),
            value[start2..end2].parse::<u32>(),
        ) {
            return Some((a, b, c));
        }
        i = dot1 + 1;
    }
    None
}

/// `parseClaudeCliVersion` (`server/drivers/claude.ts:233-235`).
pub fn parse_claude_cli_version(stdout: Option<&str>) -> Option<ClaudeCliVersion> {
    parse_version_triple(stdout.unwrap_or(""))
}

/// `versionAtLeast` (`server/drivers/acp/version-probe.ts:26-31`).
pub fn version_at_least(installed: ClaudeCliVersion, floor: ClaudeCliVersion) -> bool {
    installed >= floor
}

/// `claudeCliSupports` (`server/drivers/claude.ts:237-239`).
pub fn claude_cli_supports(version: Option<ClaudeCliVersion>, flag: &str) -> bool {
    let Some(v) = version else {
        return true;
    };
    let Some((_, floor)) = CLAUDE_FLAG_FLOORS.iter().find(|(name, _)| *name == flag) else {
        return false;
    };
    version_at_least(v, *floor)
}

/// `replaysUserMessages` (`server/drivers/claude.ts:1051`).
pub fn replays_user_messages(version: Option<ClaudeCliVersion>) -> bool {
    version.is_none_or(|v| version_at_least(v, CLAUDE_REPLAY_FLOOR))
}

/// `/^\s*--autocompact\b/m` (`server/drivers/claude.ts:809`).
pub fn help_lists_autocompact(help_stdout: &str) -> bool {
    help_stdout.lines().any(|line| {
        let trimmed = trim(line);
        let Some(rest) = trimmed.strip_prefix("--autocompact") else {
            return false;
        };
        rest.as_bytes()
            .first()
            .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
    })
}

/// `autoCompactWindow` (`server/drivers/claude.ts:184-191`).
pub fn auto_compact_window(env: &HashMap<String, String>, model: Option<&str>) -> Option<String> {
    let raw = env
        .get("OMB_CLAUDE_AUTOCOMPACT")
        .map(|s| trim(s).to_ascii_lowercase())
        .unwrap_or_default();
    if raw == "off" {
        return None;
    }
    if raw == "auto" {
        return Some("auto".to_owned());
    }
    let fallback: i64 = if model.is_some_and(|m| m.eq_ignore_ascii_case("claude-opus-5-5[1m]")) {
        1_000_000
    } else {
        DEFAULT_AUTOCOMPACT_TOKENS
    };
    let parsed = if raw.is_empty() {
        fallback as f64
    } else {
        openmausbot_runtime::js::to_number(&raw).unwrap_or(f64::NAN)
    };
    if !parsed.is_finite() || parsed <= 0.0 {
        return Some(fallback.to_string());
    }
    let floored = parsed.floor();
    let clamped = if floored >= 1_000_000.0 {
        1_000_000
    } else if floored <= 100_000.0 {
        100_000
    } else {
        floored as i64
    };
    Some(clamped.to_string())
}

/// `inheritsUserConfig` (`server/drivers/claude.ts:140-142`).
pub fn inherits_user_config(env: &HashMap<String, String>) -> bool {
    env.get("OMB_CLAUDE_INHERIT_USER_CONFIG")
        .map(String::as_str)
        == Some("1")
}

/// `unusableBuiltIns` (`server/drivers/claude-unusable-tools.ts:10-12`).
pub fn unusable_built_ins(
    isolated: bool,
    lists_tools: bool,
    guest: bool,
) -> &'static [&'static str] {
    if isolated && !lists_tools && !guest {
        BUILT_INS_NO_BOT_CAN_USE
    } else {
        &[]
    }
}

/// `stripControlPlaneEnv` (`server/credential-env.ts:50-55`).
pub fn strip_control_plane_env(env: &mut HashMap<String, String>) {
    env.retain(|key, _| {
        let upper = key.to_ascii_uppercase();
        !upper.starts_with(CONTROL_PLANE_ENV_PREFIX) && !CONTROL_PLANE_ENV.contains(&upper.as_str())
    });
}

/// `stripWorkspaceCredentialEnv` (`server/credential-env.ts:57-60`).
pub fn strip_workspace_credential_env(env: &mut HashMap<String, String>) {
    for key in WORKSPACE_CREDENTIAL_ENV {
        env.remove(*key);
    }
    strip_control_plane_env(env);
}

/// Home directory as resolved by `claude.ts:91,1181` & `claude-tool-search.ts:106`:
/// prefers `env.HOME`, then `env.USERPROFILE`, then the process's own `HOME`.
pub fn home_dir(env: &HashMap<String, String>) -> PathBuf {
    env.get("HOME")
        .filter(|s| !s.is_empty())
        .or_else(|| env.get("USERPROFILE").filter(|s| !s.is_empty()))
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// `resolveClaudeConfigDir` (`server/drivers/claude.ts:90-98`) for non-custom personal turns.
pub fn resolve_claude_config_dir(
    config_dir: Option<&str>,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    let home = home_dir(env);
    let configured = config_dir.map(trim).filter(|s| !s.is_empty()).or_else(|| {
        env.get("CLAUDE_CONFIG_DIR")
            .map(|s| trim(s))
            .filter(|s| !s.is_empty())
    });
    let expanded = match configured {
        None => home.join(".claude"),
        Some("~") => home,
        Some(rest) if rest.starts_with("~/") => home.join(&rest[2..]),
        Some(raw) => PathBuf::from(raw),
    };
    let text = expanded.to_string_lossy();
    if !expanded.is_absolute() || text.chars().any(is_cc_or_cf) {
        return None;
    }
    Some(normalize_lexical(&expanded))
}

fn is_cc_or_cf(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch as u32,
            0x00AD
                | 0x0600..=0x0605
                | 0x061C
                | 0x06DD
                | 0x070F
                | 0x0890..=0x0891
                | 0x08E2
                | 0x180E
                | 0x200B..=0x200F
                | 0x202A..=0x202E
                | 0x2060..=0x2064
                | 0x2066..=0x206F
                | 0xFEFF
                | 0xFFF9..=0xFFFB
        )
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

/// Tool-server-independent portion of `claudeEnvironment` + turn flags (`server/drivers/claude.ts:111-136,1185`).
///
/// Sets `BASH_MAX_TIMEOUT_MS` (default `86400000` if absent in `source`), `NPM_CONFIG_LOGLEVEL=error`,
/// `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1`, `CLAUDE_CODE_DISABLE_CRON=1`, and strips `CLAUDECODE`,
/// `CLAUDE_CODE_ENTRYPOINT`, `WORKSPACE_CREDENTIAL_ENV`, control-plane env (`OMB_LICENSE_KEY`,
/// `OMB_INSTALLATION_CREDENTIAL`, `OMB_CLOUD_*`), and inherited `ANTHROPIC_API_KEY` unless set in
/// `instance_env`.
pub fn claude_turn_environment(
    source: &HashMap<String, String>,
    instance_env: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut env = HashMap::with_capacity(source.len() + 4);
    env.insert(
        "BASH_MAX_TIMEOUT_MS".to_owned(),
        BASH_MAX_TIMEOUT_MS.to_string(),
    );
    for (k, v) in source {
        env.insert(k.clone(), v.clone());
    }
    env.insert("NPM_CONFIG_LOGLEVEL".to_owned(), "error".to_owned());
    if env.get("CLAUDE_CONFIG_DIR").is_some_and(|v| !v.is_empty())
        && let Some(resolved) = resolve_claude_config_dir(None, &env)
    {
        env.insert(
            "CLAUDE_CONFIG_DIR".to_owned(),
            resolved.to_string_lossy().into_owned(),
        );
    }
    env.remove("CLAUDECODE");
    env.remove("CLAUDE_CODE_ENTRYPOINT");
    strip_workspace_credential_env(&mut env);
    if !instance_env
        .get("ANTHROPIC_API_KEY")
        .is_some_and(|v| !v.is_empty())
    {
        env.remove("ANTHROPIC_API_KEY");
    }
    env.insert(
        "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS".to_owned(),
        "1".to_owned(),
    );
    env.insert("CLAUDE_CODE_DISABLE_CRON".to_owned(), "1".to_owned());
    env
}

/// `claudeInteger` (`server/drivers/claude-tool-search.ts:36-46`).
pub fn claude_integer(text: &str) -> Option<i64> {
    let value = trim(text);
    if value.len() <= 32 && is_scientific_number(value) {
        let num = value.parse::<f64>().ok()?;
        if num.is_finite()
            && num.fract() == 0.0
            && num >= (i64::MIN as f64)
            && num <= (i64::MAX as f64)
        {
            return Some(num as i64);
        }
        return None;
    }
    if value.len() <= 32
        && let Some(stripped) = parse_grouped_integer(value)
    {
        return stripped.parse::<i64>().ok();
    }
    js_parse_int_10(value)
}

fn is_scientific_number(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let digits_before = {
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        i - start
    };
    let mut digits_after = 0;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        digits_after = i - start;
    }
    if digits_before == 0 && digits_after == 0 {
        return false;
    }
    if i >= bytes.len() || (bytes[i] != b'e' && bytes[i] != b'E') {
        return false;
    }
    i += 1;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let exp_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i > exp_start && i == bytes.len()
}

fn parse_grouped_integer(s: &str) -> Option<String> {
    let mut chars = s.chars().peekable();
    let mut out = String::with_capacity(s.len());
    if let Some(&sign) = chars.peek()
        && (sign == '+' || sign == '-')
    {
        out.push(sign);
        chars.next();
    }
    let mut head = 0usize;
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() {
            out.push(c);
            head += 1;
            chars.next();
        } else {
            break;
        }
    }
    if head == 0 || head > 3 {
        return None;
    }
    let sep = *chars.peek()?;
    if !matches!(sep, '_' | ',' | ' ' | '\u{00a0}' | '\u{202f}') {
        return None;
    }
    let mut groups = 0usize;
    while let Some(c) = chars.next() {
        if c != sep {
            return None;
        }
        for _ in 0..3 {
            let d = chars.next()?;
            if !d.is_ascii_digit() {
                return None;
            }
            out.push(d);
        }
        groups += 1;
    }
    (groups >= 1).then_some(out)
}

/// JS `Number.parseInt(value, 10)` on an already-trimmed string.
fn js_parse_int_10(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let neg = if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
        true
    } else {
        if i < bytes.len() && bytes[i] == b'+' {
            i += 1;
        }
        false
    };
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return None;
    }
    let prefix = &s[start..i];
    let mag: i128 = prefix.parse().ok()?;
    let val = if neg { -mag } else { mag };
    i64::try_from(val).ok()
}

/// `claudeToolSearchValue` (`server/drivers/claude-tool-search.ts:51-58`).
pub fn claude_tool_search_value(value: Option<&str>) -> String {
    let Some(value) = value else {
        return "true".to_owned();
    };
    if value.is_empty() || value == "auto" {
        return "true".to_owned();
    }
    let Some(rest) = value.strip_prefix("auto:") else {
        return value.to_owned();
    };
    let Some(percent) = claude_integer(rest) else {
        return "true".to_owned();
    };
    if percent > 0 && percent < 100 {
        "true".to_owned()
    } else {
        value.to_owned()
    }
}

/// `claudeToolSearchOn` (`server/drivers/claude-tool-search.ts:124-130`).
pub fn claude_tool_search_on(value: &str) -> bool {
    if let Some(rest) = value.strip_prefix("auto:") {
        let Some(percent) = claude_integer(rest) else {
            return true;
        };
        return percent < 100;
    }
    !matches!(
        trim(value).to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

fn read_small_regular_file(path: &Path, no_follow: bool) -> Option<String> {
    let pre = if no_follow {
        std::fs::symlink_metadata(path).ok()?
    } else {
        std::fs::metadata(path).ok()?
    };
    if !pre.is_file() || pre.len() > SETTINGS_MAX_BYTES {
        return None;
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NONBLOCK: i32 = 0x0004;
        const O_NOFOLLOW: i32 = 0x0100;
        let mut flags = O_NONBLOCK;
        if no_follow {
            flags |= O_NOFOLLOW;
        }
        opts.custom_flags(flags);
    }
    let mut file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > SETTINGS_MAX_BYTES {
        return None;
    }
    let mut buf = String::new();
    file.read_to_string(&mut buf).ok()?;
    Some(buf)
}

fn settings_tool_search_value(file: &Path) -> Option<String> {
    let text = read_small_regular_file(file, false)?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    parsed
        .get("env")
        .and_then(Value::as_object)
        .and_then(|env| env.get("ENABLE_TOOL_SEARCH"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn checkout_root(folder: &Path) -> Option<PathBuf> {
    let git = folder.join(".git");
    let meta = std::fs::metadata(&git).ok()?;
    if !meta.is_file() {
        return Some(folder.to_path_buf());
    }
    let git_text = read_small_regular_file(&git, false).unwrap_or_default();
    let git_dir = git_text.lines().find_map(|line| {
        let rest = line.strip_prefix("gitdir:")?;
        let trimmed = trim(rest);
        (!trimmed.is_empty()).then_some(trimmed)
    });
    let Some(git_dir) = git_dir else {
        return Some(folder.to_path_buf());
    };
    let worktree = normalize_lexical(&folder.join(git_dir));
    let common_raw = read_small_regular_file(&worktree.join("commondir"), false)?;
    let common_dir = trim(&common_raw);
    if common_dir.is_empty() {
        return Some(folder.to_path_buf());
    }
    let common = normalize_lexical(&worktree.join(common_dir));
    if common.file_name().and_then(|n| n.to_str()) == Some(".git")
        && let Some(parent) = common.parent()
    {
        return Some(parent.to_path_buf());
    }
    Some(folder.to_path_buf())
}

fn local_settings_folder(cwd: &Path, home: &Path) -> PathBuf {
    if cfg!(windows) {
        return cwd.to_path_buf();
    }
    let mut folder = cwd.to_path_buf();
    loop {
        if let Some(root) = checkout_root(&folder) {
            return if root == home {
                cwd.to_path_buf()
            } else {
                root
            };
        }
        let Some(parent) = folder.parent() else {
            return cwd.to_path_buf();
        };
        if parent == folder {
            return cwd.to_path_buf();
        }
        folder = parent.to_path_buf();
    }
}

/// `claudeToolSearchSetting` (`server/drivers/claude-tool-search.ts:105-120`).
pub fn claude_tool_search_setting(cwd: &Path, env: &HashMap<String, String>) -> String {
    let home = home_dir(env);
    let local = local_settings_folder(cwd, &home);
    let config_dir = env
        .get("CLAUDE_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"));
    let mut files = vec![local.join(".claude").join("settings.local.json")];
    if local != cwd {
        files.push(cwd.join(".claude").join("settings.local.json"));
    }
    files.push(cwd.join(".claude").join("settings.json"));
    files.push(config_dir.join("settings.json"));
    for file in files {
        if let Some(value) = settings_tool_search_value(&file) {
            return claude_tool_search_value(Some(&value));
        }
    }
    claude_tool_search_value(env.get("ENABLE_TOOL_SEARCH").map(String::as_str))
}

/// `readClaudeAuthSettings` (`server/drivers/claude.ts:159-180`).
pub fn read_claude_auth_settings(
    env: &HashMap<String, String>,
    instance_env: &HashMap<String, String>,
) -> Obj {
    if CLAUDE_ACCOUNT_ENV_KEYS
        .iter()
        .any(|key| instance_env.get(*key).is_some_and(|v| !v.is_empty()))
    {
        return Obj::new();
    }
    let Some(config_dir) = resolve_claude_config_dir(None, env) else {
        return Obj::new();
    };
    let Some(raw) = read_small_regular_file(&config_dir.join("settings.json"), false) else {
        return Obj::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return Obj::new();
    };
    let mut auth_env = Obj::new();
    if let Some(env_obj) = parsed.get("env").and_then(Value::as_object) {
        for key in CLAUDE_ACCOUNT_ENV_KEYS {
            if !key.ends_with("_FILE_DESCRIPTOR")
                && let Some(val) = env_obj.get(*key).and_then(Value::as_str)
            {
                auth_env.insert((*key).to_owned(), Value::String(val.to_owned()));
            }
        }
    }
    let mut out = Obj::new();
    if !auth_env.is_empty() {
        out.insert("env".to_owned(), Value::Object(auth_env));
    }
    if let Some(helper) = parsed
        .get("apiKeyHelper")
        .and_then(Value::as_str)
        .filter(|s| !trim(s).is_empty())
    {
        out.insert("apiKeyHelper".to_owned(), Value::String(helper.to_owned()));
    }
    out
}

fn is_hook_matcher(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    let matcher_ok = obj.get("matcher").is_none_or(Value::is_string);
    let hooks_ok = obj
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| {
            hooks.iter().all(|hook| {
                hook.as_object()
                    .and_then(|h| h.get("type"))
                    .is_some_and(Value::is_string)
            })
        });
    matcher_ok && hooks_ok
}

fn filter_entries(
    value: Option<&Value>,
    keep: impl Fn(&Value, &str) -> Option<Value>,
) -> Option<Value> {
    let obj = value?.as_object()?;
    let mut out = Obj::new();
    for (name, entry) in obj {
        if let Some(kept) = keep(entry, name) {
            out.insert(name.clone(), kept);
        }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

fn read_bot_settings(file: &Path, cwd: &Path) -> Option<Value> {
    let real = std::fs::canonicalize(file).ok()?;
    let parent_grand = file.parent()?.parent()?;
    let expected = std::fs::canonicalize(parent_grand)
        .ok()?
        .join(".claude")
        .join("settings.json");
    if real != expected {
        return None;
    }
    if let Ok(cwd_real) = std::fs::canonicalize(cwd.join(".claude").join("settings.json"))
        && cwd_real == real
    {
        return None;
    }
    let text = read_small_regular_file(&real, true)?;
    serde_json::from_str(&text).ok()
}

/// `botSettingsFor` (`server/drivers/claude-bot-settings.ts:72-85`).
pub fn bot_settings_for(
    file: Option<&Path>,
    cwd: &Path,
    process_env: &HashMap<String, String>,
) -> Obj {
    let Some(parsed) = file.and_then(|f| read_bot_settings(f, cwd)) else {
        return Obj::new();
    };
    let Some(obj) = parsed.as_object() else {
        return Obj::new();
    };
    let mut out = Obj::new();
    if let Some(hooks) = filter_entries(obj.get("hooks"), |matchers, _| {
        let kept: Vec<Value> = matchers
            .as_array()?
            .iter()
            .filter(|m| is_hook_matcher(m))
            .cloned()
            .collect();
        (!kept.is_empty()).then_some(Value::Array(kept))
    }) {
        out.insert("hooks".to_owned(), hooks);
    }
    if let Some(plugins) = filter_entries(obj.get("enabledPlugins"), |on, _| {
        if on.is_boolean()
            || on
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string))
        {
            Some(on.clone())
        } else {
            None
        }
    }) {
        out.insert("enabledPlugins".to_owned(), plugins);
    }
    if let Some(markets) = filter_entries(obj.get("extraKnownMarketplaces"), |m, _| {
        m.is_object().then(|| m.clone())
    }) {
        out.insert("extraKnownMarketplaces".to_owned(), markets);
    }
    if let Some(perms) = filter_entries(obj.get("permissions"), |rules, key| {
        if !matches!(key, "allow" | "ask" | "deny" | "additionalDirectories") {
            return None;
        }
        let kept: Vec<Value> = rules
            .as_array()?
            .iter()
            .filter(|rule| rule.is_string())
            .cloned()
            .collect();
        (!kept.is_empty()).then_some(Value::Array(kept))
    }) {
        out.insert("permissions".to_owned(), perms);
    }
    if let Some(env_map) = filter_entries(obj.get("env"), |value, name| {
        (value.is_string() && !process_env.contains_key(name)).then(|| value.clone())
    }) {
        out.insert("env".to_owned(), env_map);
    }
    out
}

/// `withBotSettings` (`server/drivers/claude-bot-settings.ts:88-97`).
pub fn with_bot_settings(bot: &Obj, own: &Obj) -> Obj {
    match merge_settings_value(&Value::Object(bot.clone()), &Value::Object(own.clone())) {
        Value::Object(map) => map,
        _ => Obj::new(),
    }
}

fn merge_settings_value(base: &Value, over: &Value) -> Value {
    if let (Some(base_arr), Some(over_arr)) = (base.as_array(), over.as_array()) {
        let mut out = base_arr.clone();
        for item in over_arr {
            // JS `Array.prototype.includes` compares objects/arrays by reference identity, so two
            // parsed JSON objects or arrays are never deduplicated; only primitives deduplicate.
            let is_dup = !(item.is_object() || item.is_array()) && base_arr.contains(item);
            if !is_dup {
                out.push(item.clone());
            }
        }
        return Value::Array(out);
    }
    let (Some(base_obj), Some(over_obj)) = (base.as_object(), over.as_object()) else {
        return over.clone();
    };
    let mut keys: Vec<&String> = Vec::with_capacity(base_obj.len() + over_obj.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(base_obj.len() + over_obj.len());
    for k in base_obj.keys().chain(over_obj.keys()) {
        if seen.insert(k.as_str()) {
            keys.push(k);
        }
    }
    let mut out = Obj::with_capacity(keys.len());
    for k in keys {
        let merged = match (base_obj.get(k), over_obj.get(k)) {
            (Some(b), Some(o)) => merge_settings_value(b, o),
            (Some(b), None) => b.clone(),
            (None, Some(o)) => o.clone(),
            (None, None) => unreachable!(),
        };
        out.insert(k.clone(), merged);
    }
    Value::Object(out)
}

/// Builds the `--settings` JSON object (`server/drivers/claude.ts:1164-1191`):
/// `authSettings` + `env` (`ENABLE_TOOL_SEARCH` + `CLAUDE_CODE_DISABLE_AUTO_MEMORY` when isolated) +
/// `claudeMdExcludes` (when isolated) + `hooks` (when enabled), merged over `botSettingsFor`.
pub fn build_settings(
    cwd: &Path,
    turn_env: &HashMap<String, String>,
    instance_env: &HashMap<String, String>,
    bot_settings_file: Option<&Path>,
    isolated: bool,
    hooks: Option<&Obj>,
) -> (String, Obj) {
    let tool_search = claude_tool_search_setting(cwd, turn_env);
    let auth_settings = if isolated {
        read_claude_auth_settings(turn_env, instance_env)
    } else {
        Obj::new()
    };
    let mut own = auth_settings.clone();
    let mut env_obj = auth_settings
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    env_obj.insert(
        "ENABLE_TOOL_SEARCH".to_owned(),
        Value::String(tool_search.clone()),
    );
    if isolated {
        env_obj.insert(
            "CLAUDE_CODE_DISABLE_AUTO_MEMORY".to_owned(),
            Value::String("1".to_owned()),
        );
    }
    own.insert("env".to_owned(), Value::Object(env_obj));
    if isolated {
        let home = home_dir(turn_env);
        own.insert(
            "claudeMdExcludes".to_owned(),
            json!([
                home.join(".claude")
                    .join("CLAUDE.md")
                    .to_string_lossy()
                    .into_owned(),
                home.join(".claude")
                    .join("rules")
                    .join("**")
                    .to_string_lossy()
                    .into_owned(),
            ]),
        );
    }
    if let Some(hooks) = hooks {
        own.insert("hooks".to_owned(), Value::Object(hooks.clone()));
    }
    let bot_settings = bot_settings_for(bot_settings_file, cwd, turn_env);
    (tool_search, with_bot_settings(&bot_settings, &own))
}

/// Convenience wrapper omitting `hooks`, retained for existing unit tests.
pub fn build_non_hook_settings(
    cwd: &Path,
    turn_env: &HashMap<String, String>,
    instance_env: &HashMap<String, String>,
    bot_settings_file: Option<&Path>,
    isolated: bool,
) -> (String, Obj) {
    build_settings(
        cwd,
        turn_env,
        instance_env,
        bot_settings_file,
        isolated,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorded() -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("data")
            .join("launch-cases.json");
        serde_json::from_str(&std::fs::read_to_string(path).expect("launch-cases.json"))
            .expect("valid JSON")
    }

    #[test]
    fn matches_every_recorded_oracle_launch_case() {
        let data = recorded();
        let c = &data["constants"];
        assert_eq!(BASH_MAX_TIMEOUT_MS, c["bashMaxTimeoutMs"].as_u64().unwrap());
        let str_list = |v: &Value| -> Vec<String> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            BUILT_INS_NO_BOT_CAN_USE
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>(),
            str_list(&c["builtInsNoBotCanUse"])
        );
        assert_eq!(
            CLAUDE_ACCOUNT_ENV_KEYS
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>(),
            str_list(&c["claudeAccountEnvKeys"])
        );
        assert_eq!(
            WORKSPACE_CREDENTIAL_ENV
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>(),
            str_list(&c["workspaceCredentialEnv"])
        );
        assert_eq!(
            CONTROL_PLANE_ENV
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>(),
            str_list(&c["controlPlaneEnv"])
        );
        assert_eq!(
            CONTROL_PLANE_ENV_PREFIX,
            c["controlPlaneEnvPrefix"].as_str().unwrap()
        );
        let replay = c["claudeReplayFloor"].as_array().unwrap();
        assert_eq!(
            CLAUDE_REPLAY_FLOOR,
            (
                replay[0].as_u64().unwrap() as u32,
                replay[1].as_u64().unwrap() as u32,
                replay[2].as_u64().unwrap() as u32,
            )
        );
        for (flag, arr) in c["claudeFlagFloors"].as_object().unwrap() {
            let a = arr.as_array().unwrap();
            let expected = (
                a[0].as_u64().unwrap() as u32,
                a[1].as_u64().unwrap() as u32,
                a[2].as_u64().unwrap() as u32,
            );
            let actual = CLAUDE_FLAG_FLOORS
                .iter()
                .find(|(name, _)| *name == flag.as_str())
                .map(|(_, v)| *v)
                .unwrap_or_else(|| panic!("missing flag floor for {flag}"));
            assert_eq!(actual, expected, "flag floor {flag}");
        }

        // autoCompactWindow (21 cases)
        for case in data["autoCompactCases"].as_array().unwrap() {
            let mut env = HashMap::new();
            if let Some(raw) = case["raw"].as_str() {
                env.insert("OMB_CLAUDE_AUTOCOMPACT".to_owned(), raw.to_owned());
            }
            let model = case["model"].as_str();
            let expected = case["out"].as_str().map(str::to_owned);
            assert_eq!(
                auto_compact_window(&env, model),
                expected,
                "autoCompact case {case}"
            );
        }

        // parseClaudeCliVersion (9 cases)
        for case in data["versionParseCases"].as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            let expected = case["out"].as_array().map(|a| {
                (
                    a[0].as_u64().unwrap() as u32,
                    a[1].as_u64().unwrap() as u32,
                    a[2].as_u64().unwrap() as u32,
                )
            });
            assert_eq!(
                parse_claude_cli_version(Some(input)),
                expected,
                "versionParse case {input:?}"
            );
        }

        // claudeCliSupports & replaysUserMessages (17 versions × 8 flags)
        for case in data["versionSupportCases"].as_array().unwrap() {
            let version = case["version"].as_array().map(|a| {
                (
                    a[0].as_u64().unwrap() as u32,
                    a[1].as_u64().unwrap() as u32,
                    a[2].as_u64().unwrap() as u32,
                )
            });
            for (flag, expected) in case["flags"].as_object().unwrap() {
                assert_eq!(
                    claude_cli_supports(version, flag),
                    expected.as_bool().unwrap(),
                    "claudeCliSupports({version:?}, {flag})"
                );
            }
            assert_eq!(
                replays_user_messages(version),
                case["replaysUserMessages"].as_bool().unwrap(),
                "replaysUserMessages({version:?})"
            );
        }

        // unusableBuiltIns (5 cases)
        for case in data["unusableBuiltInsCases"].as_array().unwrap() {
            let inp = &case["input"];
            let actual: Vec<String> = unusable_built_ins(
                inp["isolated"].as_bool().unwrap(),
                inp["listsTools"].as_bool().unwrap(),
                inp["guest"].as_bool().unwrap(),
            )
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
            assert_eq!(actual, str_list(&case["out"]), "unusableBuiltIns {inp}");
        }

        // claudeToolSearchValue & claudeToolSearchOn (31 cases)
        for case in data["toolSearchValueCases"].as_array().unwrap() {
            let raw = case["raw"].as_str();
            let expected_val = case["value"].as_str().unwrap();
            let expected_on = case["on"].as_bool().unwrap();
            let actual = claude_tool_search_value(raw);
            assert_eq!(actual, expected_val, "toolSearchValue({raw:?})");
            assert_eq!(
                claude_tool_search_on(&actual),
                expected_on,
                "toolSearchOn({actual:?})"
            );
        }

        // stripWorkspaceCredentialEnv
        let strip_case = &data["stripWorkspaceCredentialEnvCase"];
        let mut env: HashMap<String, String> = strip_case["input"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
            .collect();
        strip_workspace_credential_env(&mut env);
        let expected_env: HashMap<String, String> = strip_case["out"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
            .collect();
        assert_eq!(env, expected_env);

        // withBotSettings (3 cases, including JSON key order)
        for case in data["withBotSettingsCases"].as_array().unwrap() {
            let bot = case["bot"].as_object().unwrap();
            let own = case["own"].as_object().unwrap();
            let actual = Value::Object(with_bot_settings(bot, own));
            assert_eq!(
                serde_json::to_string(&actual).unwrap(),
                serde_json::to_string(&case["out"]).unwrap(),
                "withBotSettings {case}"
            );
        }

        // botSettingsFor (filtered, sameCwd, symlink)
        let dir = std::env::temp_dir().join(format!("orb-launch-test-{}", uuid::Uuid::new_v4()));
        let bot_dir = dir.join("bot-home");
        let cwd_dir = dir.join("thread-cwd");
        std::fs::create_dir_all(bot_dir.join(".claude")).unwrap();
        std::fs::create_dir_all(&cwd_dir).unwrap();
        let bot_file = bot_dir.join(".claude").join("settings.json");
        std::fs::write(
            &bot_file,
            serde_json::to_string(&json!({
                "hooks": {
                    "PostToolUse": [
                        { "matcher": "", "hooks": [{ "type": "command", "command": "echo hi" }] },
                        { "bad": true }
                    ],
                    "InvalidEvent": "nope"
                },
                "enabledPlugins": { "okBool": true, "okArr": ["a", "b"], "badArr": [1], "badStr": "yes" },
                "extraKnownMarketplaces": { "m1": { "source": "x" }, "bad": "no" },
                "permissions": { "allow": ["Read", 5], "deny": ["Bash"], "unknownKey": ["X"] },
                "env": { "BOT_ONLY": "v1", "IN_PROCESS": "ignored", "BAD_NUM": 42 },
                "unrecognizedTop": { "dropped": true }
            }))
            .unwrap(),
        )
        .unwrap();
        let mut proc_env = HashMap::new();
        proc_env.insert("IN_PROCESS".to_owned(), "host".to_owned());
        assert_eq!(
            Value::Object(bot_settings_for(Some(&bot_file), &cwd_dir, &proc_env)),
            data["botSettingsForCases"]["filtered"]
        );
        assert_eq!(
            Value::Object(bot_settings_for(Some(&bot_file), &bot_dir, &HashMap::new())),
            data["botSettingsForCases"]["sameCwd"]
        );
        #[cfg(unix)]
        {
            let link_dir = dir.join("link-bot");
            std::fs::create_dir_all(link_dir.join(".claude")).unwrap();
            let link_file = link_dir.join(".claude").join("settings.json");
            std::os::unix::fs::symlink(&bot_file, &link_file).unwrap();
            assert_eq!(
                Value::Object(bot_settings_for(
                    Some(&link_file),
                    &cwd_dir,
                    &HashMap::new()
                )),
                data["botSettingsForCases"]["symlink"]
            );
        }

        // claudeToolSearchSetting precedence (local > cwd > user > env)
        let ts_home = dir.join("ts-home");
        let ts_repo = dir.join("ts-repo");
        let ts_sub = ts_repo.join("sub");
        std::fs::create_dir_all(ts_home.join(".claude")).unwrap();
        std::fs::create_dir_all(ts_repo.join(".git")).unwrap();
        std::fs::create_dir_all(ts_repo.join(".claude")).unwrap();
        std::fs::create_dir_all(ts_sub.join(".claude")).unwrap();
        let mut ts_env = HashMap::new();
        ts_env.insert("HOME".to_owned(), ts_home.to_string_lossy().into_owned());
        ts_env.insert("ENABLE_TOOL_SEARCH".to_owned(), "off".to_owned());
        std::fs::write(
            ts_home.join(".claude").join("settings.json"),
            r#"{"env":{"ENABLE_TOOL_SEARCH":"false"}}"#,
        )
        .unwrap();
        assert_eq!(
            claude_tool_search_setting(&ts_sub, &ts_env),
            data["toolSearchPrecedence"]["fromUser"].as_str().unwrap()
        );
        ts_env.remove("ENABLE_TOOL_SEARCH");
        std::fs::write(
            ts_sub.join(".claude").join("settings.json"),
            r#"{"env":{"ENABLE_TOOL_SEARCH":"auto:100"}}"#,
        )
        .unwrap();
        assert_eq!(
            claude_tool_search_setting(&ts_sub, &ts_env),
            data["toolSearchPrecedence"]["fromProject"]
                .as_str()
                .unwrap()
        );
        std::fs::write(
            ts_sub.join(".claude").join("settings.local.json"),
            r#"{"env":{"ENABLE_TOOL_SEARCH":"auto:50"}}"#,
        )
        .unwrap();
        assert_eq!(
            claude_tool_search_setting(&ts_sub, &ts_env),
            data["toolSearchPrecedence"]["fromCwdLocal"]
                .as_str()
                .unwrap()
        );
        std::fs::write(
            ts_repo.join(".claude").join("settings.local.json"),
            r#"{"env":{"ENABLE_TOOL_SEARCH":"0"}}"#,
        )
        .unwrap();
        assert_eq!(
            claude_tool_search_setting(&ts_sub, &ts_env),
            data["toolSearchPrecedence"]["fromRepoLocal"]
                .as_str()
                .unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turn_environment_sets_four_value_vars_and_strips_forbidden_keys() {
        let mut source = HashMap::new();
        source.insert("HOME".to_owned(), "/tmp/place".to_owned());
        source.insert("CLAUDECODE".to_owned(), "1".to_owned());
        source.insert("CLAUDE_CODE_ENTRYPOINT".to_owned(), "cli".to_owned());
        source.insert("XAI_API_KEY".to_owned(), "secret".to_owned());
        source.insert("OMB_CLOUD_FOO".to_owned(), "secret".to_owned());
        source.insert("omb_license_key".to_owned(), "secret".to_owned());
        source.insert("ANTHROPIC_API_KEY".to_owned(), "parent-key".to_owned());
        source.insert("OMB_CLOUDFLARED_PATH".to_owned(), "/bin/cf".to_owned());
        let env = claude_turn_environment(&source, &HashMap::new());
        assert_eq!(
            env.get("BASH_MAX_TIMEOUT_MS").map(String::as_str),
            Some("86400000")
        );
        assert_eq!(
            env.get("NPM_CONFIG_LOGLEVEL").map(String::as_str),
            Some("error")
        );
        assert_eq!(
            env.get("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            env.get("CLAUDE_CODE_DISABLE_CRON").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            env.get("OMB_CLOUDFLARED_PATH").map(String::as_str),
            Some("/bin/cf")
        );
        for forbidden in [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "XAI_API_KEY",
            "OMB_CLOUD_FOO",
            "omb_license_key",
            "ANTHROPIC_API_KEY",
        ] {
            assert!(!env.contains_key(forbidden), "{forbidden} must be stripped");
        }
        // Explicit BASH_MAX_TIMEOUT_MS in source is preserved, NPM_CONFIG_LOGLEVEL is overridden.
        source.insert("BASH_MAX_TIMEOUT_MS".to_owned(), "120000".to_owned());
        source.insert("NPM_CONFIG_LOGLEVEL".to_owned(), "verbose".to_owned());
        let env2 = claude_turn_environment(&source, &HashMap::new());
        assert_eq!(
            env2.get("BASH_MAX_TIMEOUT_MS").map(String::as_str),
            Some("120000")
        );
        assert_eq!(
            env2.get("NPM_CONFIG_LOGLEVEL").map(String::as_str),
            Some("error")
        );
    }

    #[test]
    fn help_lists_autocompact_respects_word_boundary() {
        assert!(help_lists_autocompact(
            "Options:\n  --autocompact <tokens>  Compaction window\n"
        ));
        assert!(help_lists_autocompact("--autocompact"));
        assert!(!help_lists_autocompact("  --autocompact_mode <x>\n"));
        assert!(!help_lists_autocompact("  --model <model>\n"));
    }
}
