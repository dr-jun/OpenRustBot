//! Observability, edition, server updates, announcements, decisions, admin activity, thread
//! events, bot activity, plan usage, diagnostics, and provider key validation (features F37, F38,
//! F39, plus `GET /api/edition`).
//!
//! Faithful port of:
//! - `server/enterprise.ts` (edition status on a personal server)
//! - `server/update-check.ts`, `server/server-update.ts` (offline update metadata & host runner)
//! - `server/announcements/feed.ts`, `server/announcements/release-notes.ts` (bundled + disk cache)
//! - `server/decision-log.ts` (reading, range filtering, CSV export)
//! - `server/admin-activity.ts` (reading, activity merge, filtering, CSV export)
//! - `server/thread-events.ts` (`isRuntimeEvent`, `isNativeRecord`, tail reader, merged inspector)
//! - `server/activity.ts` (`readBotActivity`, `describedTool`, `bridgedCallName`)
//! - `server/plan-usage.ts` (instance fleet expansion, offline credential inspection)
//! - `server/perf/bot-footprint.ts`, `server/bot-memory-cap.ts` (bot footprint report)
//! - `server/provider-key-check.ts` (provider kinds & URL validation)
//! - `server/browser-engine.ts` (uninstallable platform / incomplete bundle detection)

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use serde_json::{Value, json};

use crate::claude::ClaudeInstance;
use crate::js::{Obj, iso, stringify_raw, trim};
use crate::js_date::{self, Parsed};
use crate::tools::redact_secrets;
use crate::usage_ledger::{Range, csv_cell, month_key};

pub const SERVER_VERSION: &str = "0.1.177";

// ============================================================================
// Edition (`server/enterprise.ts`)
// ============================================================================

const LAYER_WITHOUT_KEY: &str = "enterprise layer present but OMB_LICENSE_KEY is not set";

fn has_layer_entry(dir: &Path) -> bool {
    dir.join("server/index.ts").exists() || dir.join("server/index.js").exists()
}

fn oracle_root_from_engines(engines: &HashMap<String, ClaudeInstance>) -> Option<PathBuf> {
    let claude = engines.get("claude")?;
    let cli = &claude.cli;
    // `<repo>/server/testing/fake-claude-cli.ts` -> `<repo>`
    if cli.file_name().and_then(|s| s.to_str()) == Some("fake-claude-cli.ts") {
        return cli
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .map(Path::to_path_buf);
    }
    None
}

fn enterprise_layer_present(
    env: &HashMap<String, String>,
    engines: &HashMap<String, ClaudeInstance>,
) -> bool {
    if let Some(dir) = env.get("OMB_ENTERPRISE_DIR").filter(|s| !s.is_empty()) {
        return has_layer_entry(Path::new(dir));
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(oracle) = env.get("OMB_ORACLE_DIR").filter(|s| !s.is_empty()) {
        dirs.push(Path::new(oracle).join("enterprise"));
    }
    if let Some(root) = oracle_root_from_engines(engines) {
        dirs.push(root.join("enterprise"));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        dirs.push(dir.join("enterprise"));
        if let Some(parent) = dir.parent() {
            dirs.push(parent.join("enterprise"));
        }
    }
    dirs.iter().any(|d| has_layer_entry(d))
}

/// `editionStatus()` on a personal self-hosted place (where `OMB_LICENSE_KEY` is unset).
pub fn edition_status(
    env: &HashMap<String, String>,
    engines: &HashMap<String, ClaudeInstance>,
) -> Value {
    let mut out = Obj::new();
    out.insert("edition".to_owned(), Value::String("oss".to_owned()));
    out.insert("features".to_owned(), Value::Array(Vec::new()));
    if enterprise_layer_present(env, engines) {
        out.insert(
            "notice".to_owned(),
            Value::String(LAYER_WITHOUT_KEY.to_owned()),
        );
    }
    Value::Object(out)
}

/// `editionForMembers(status)`: strips `expiresInDays`, `graceEndsAt`, and `notice`.
pub fn edition_for_members(status: &Value) -> Value {
    let Some(map) = status.as_object() else {
        return status.clone();
    };
    let mut out = Obj::new();
    for (k, v) in map {
        if !matches!(k.as_str(), "expiresInDays" | "graceEndsAt" | "notice") {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

// ============================================================================
// Server Updates (`server/update-check.ts`, `server/server-update.ts`)
// ============================================================================

const PODMAN_SERVICE_DIR: &str = "~/.local/share/openmausbot";
pub const SERVER_UPDATE_DIR: &str = "/run/omb-update";
pub const SERVER_UPDATE_DIR_ENV: &str = "OMB_SERVER_UPDATE_DIR";
pub const REQUEST_GAP_MS: i64 = 5 * 60_000;
pub const START_WAIT_MS: i64 = 2 * 60_000;
const RUNNING_FOR_MS: i64 = 2 * 60 * 60_000;
const SHOWN_FOR_MS: i64 = 60 * 60_000;
const PENDING_FILE: &str = "server-update.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    Desktop,
    Managed,
    PodmanService,
    Docker,
    Podman,
    Npm,
    Git,
    Unknown,
}

impl InstallKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Managed => "managed",
            Self::PodmanService => "podman-service",
            Self::Docker => "docker",
            Self::Podman => "podman",
            Self::Npm => "npm",
            Self::Git => "git",
            Self::Unknown => "unknown",
        }
    }
}

pub fn podman_service_dir(env: &HashMap<String, String>) -> String {
    let dir = env
        .get("OMB_PODMAN_SERVICE")
        .map(|s| trim(s))
        .unwrap_or_default();
    let valid_prefix = dir.starts_with("~/") || dir.starts_with('/');
    let valid_chars = !dir.is_empty()
        && dir
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'@' | b'-'));
    let no_dotdot = !dir.split('/').any(|p| p == "..");
    if valid_prefix && valid_chars && no_dotdot {
        dir.trim_end_matches('/').to_owned()
    } else {
        PODMAN_SERVICE_DIR.to_owned()
    }
}

pub fn update_channel(env: &HashMap<String, String>) -> &'static str {
    if env
        .get("OMB_UPDATE_CHANNEL")
        .is_some_and(|v| trim(v).eq_ignore_ascii_case("newest"))
    {
        "newest"
    } else {
        "stable"
    }
}

pub fn install_kind(
    desktop_managed: bool,
    managed: bool,
    env: &HashMap<String, String>,
    engines: &HashMap<String, ClaudeInstance>,
) -> InstallKind {
    if desktop_managed {
        return InstallKind::Desktop;
    }
    if managed {
        return InstallKind::Managed;
    }
    if env
        .get("OMB_PODMAN_SERVICE")
        .is_some_and(|v| !trim(v).is_empty())
    {
        return InstallKind::PodmanService;
    }
    if Path::new("/.dockerenv").exists() {
        return InstallKind::Docker;
    }
    if Path::new("/run/.containerenv").exists() {
        return InstallKind::Podman;
    }
    let mut candidate_roots: Vec<PathBuf> = Vec::new();
    if let Some(oracle) = env.get("OMB_ORACLE_DIR").filter(|s| !s.is_empty()) {
        candidate_roots.push(PathBuf::from(oracle));
    }
    if let Some(root) = oracle_root_from_engines(engines) {
        candidate_roots.push(root);
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidate_roots.push(cwd);
    }
    for root in &candidate_roots {
        if root
            .components()
            .any(|c| matches!(c, Component::Normal(s) if s == "node_modules"))
        {
            return InstallKind::Npm;
        }
    }
    for root in &candidate_roots {
        if root.join(".git").exists() {
            return InstallKind::Git;
        }
    }
    InstallKind::Unknown
}

pub fn update_command(
    install: InstallKind,
    env: &HashMap<String, String>,
) -> Option<(String, bool)> {
    match install {
        InstallKind::Docker => Some(("git pull && ./update.sh".to_owned(), false)),
        InstallKind::PodmanService => Some((format!("{}/update.sh", podman_service_dir(env)), false)),
        InstallKind::Podman => Some((
            "git pull && cd deploy/podman && PODMAN_COMPOSE_PROVIDER=podman-compose podman compose --env-file .env -f compose.yaml up -d --build".to_owned(),
            false,
        )),
        InstallKind::Npm => Some(("npm install -g openmausbot@latest".to_owned(), true)),
        InstallKind::Git => Some(("git pull && pnpm install".to_owned(), true)),
        InstallKind::Desktop | InstallKind::Managed | InstallKind::Unknown => None,
    }
}

/// Offline `UpdateCheck` base shape (`server/update-check.ts:123-128`), without making outbound
/// GitHub API calls.
pub fn offline_update_check(install: InstallKind, env: &HashMap<String, String>) -> Value {
    let mut out = Obj::new();
    out.insert(
        "current".to_owned(),
        Value::String(SERVER_VERSION.to_owned()),
    );
    out.insert(
        "install".to_owned(),
        Value::String(install.as_str().to_owned()),
    );
    out.insert("available".to_owned(), Value::Bool(false));
    if let Some((command, restart)) = update_command(install, env) {
        out.insert("command".to_owned(), Value::String(command));
        out.insert("restart".to_owned(), Value::Bool(restart));
    }
    Value::Object(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRunner {
    pub layout: String,
    pub dir: String,
    pub held: bool,
    pub release: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRun {
    pub run: u64,
    pub state: String,
    pub result: Option<String>,
    pub at: i64,
    pub version: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct HostFacts {
    pub runner: Option<HostRunner>,
    pub writable: bool,
    pub last: Option<HostRun>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUpdate {
    pub at: i64,
    pub baseline: u64,
    pub from: String,
}

const HOST_RESULTS: &[&str] = &[
    "updated",
    "rolled-back",
    "rollback-failed",
    "busy",
    "refused",
    "older",
    "held",
    "too-soon",
    "no-updater",
    "failed",
    "not-retried",
    "stale",
    "unreleased",
    "unsafe",
    "no-room",
];

fn parse_kv_fields(text: &str) -> HashMap<String, String> {
    let capped = if text.len() > 4096 {
        let mut end = 4096;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        &text[..end]
    } else {
        text
    };
    let mut out = HashMap::new();
    for line in capped.split('\n') {
        let trimmed = trim(line);
        if let Some((key, val)) = trimmed.split_once('=')
            && !key.is_empty()
            && key.bytes().all(|b| b.is_ascii_lowercase())
            && !out.contains_key(key)
        {
            out.insert(key.to_owned(), val.to_owned());
        }
    }
    out
}

fn is_safe_runner_dir(dir: &str) -> bool {
    let Some(rest) = dir.strip_prefix('/') else {
        return false;
    };
    rest.len() <= 200
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
}

fn is_semver_digits(version: &str) -> bool {
    let mut parts = version.split('.');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    [a, b, c]
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn is_valid_host_detail(detail: &str) -> bool {
    let mut parts = detail.split(' ');
    let (Some(path), Some(owner), Some(mode), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if !is_safe_runner_dir(path) {
        return false;
    }
    let Some((user, group)) = owner.split_once(':') else {
        return false;
    };
    let valid_ident = |s: &str| {
        (1..=64).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    if !valid_ident(user) || !valid_ident(group) {
        return false;
    }
    (3..=4).contains(&mode.len()) && mode.bytes().all(|b| (b'0'..=b'7').contains(&b))
}

pub fn parse_runner(text: Option<&str>) -> Option<HostRunner> {
    let f = parse_kv_fields(text?);
    let layout = f.get("layout")?.as_str();
    let dir = f.get("dir")?.as_str();
    if !matches!(layout, "installer" | "compose") || !is_safe_runner_dir(dir) {
        return None;
    }
    Some(HostRunner {
        layout: layout.to_owned(),
        dir: dir.to_owned(),
        held: f.get("held").map(String::as_str) == Some("yes"),
        release: f.get("release").map(String::as_str) != Some("no"),
    })
}

pub fn parse_run(text: Option<&str>) -> Option<HostRun> {
    let f = parse_kv_fields(text?);
    let run_s = f.get("run")?;
    let at_s = f.get("at")?;
    if !(1..=9).contains(&run_s.len())
        || !run_s.bytes().all(|b| b.is_ascii_digit())
        || !(1..=12).contains(&at_s.len())
        || !at_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let run = run_s.parse::<u64>().ok()?;
    let at = at_s.parse::<i64>().ok()?.checked_mul(1000)?;
    let state = f.get("state")?.as_str();
    if !matches!(state, "running" | "done") {
        return None;
    }
    let result = f.get("result").cloned();
    if state == "done" && !result.as_deref().is_some_and(|r| HOST_RESULTS.contains(&r)) {
        return None;
    }
    let version = f.get("version").filter(|v| is_semver_digits(v)).cloned();
    let detail = f.get("detail").filter(|d| is_valid_host_detail(d)).cloned();
    Some(HostRun {
        run,
        state: state.to_owned(),
        result: if state == "done" { result } else { None },
        at,
        version,
        detail,
    })
}

pub fn read_host_facts(dir: Option<&Path>) -> HostFacts {
    let Some(dir) = dir else {
        return HostFacts::default();
    };
    let req_dir = dir.join("request");
    let writable = fs::metadata(&req_dir).is_ok_and(|m| m.is_dir() && !m.permissions().readonly());
    let runner_text = fs::read_to_string(dir.join("status/runner")).ok();
    let last_text = fs::read_to_string(dir.join("status/last")).ok();
    HostFacts {
        runner: parse_runner(runner_text.as_deref()),
        writable,
        last: parse_run(last_text.as_deref()),
    }
}

pub fn read_pending_update(data_dir: &Path) -> Option<PendingUpdate> {
    let text = fs::read_to_string(data_dir.join(PENDING_FILE)).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    let obj = val.as_object()?;
    let at = obj.get("at")?.as_f64()? as i64;
    let baseline = obj.get("baseline")?.as_u64()?;
    let from = obj.get("from")?.as_str()?.to_owned();
    Some(PendingUpdate { at, baseline, from })
}

pub fn server_update_status(
    install: InstallKind,
    env: &HashMap<String, String>,
    data_dir: &Path,
    active_turns: usize,
    now_ms: i64,
) -> (Value, String, bool) {
    let follows_stable = update_channel(env) == "stable";
    let dir_override = env
        .get(SERVER_UPDATE_DIR_ENV)
        .map(|s| trim(s))
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let dir = dir_override
        .or_else(|| (install == InstallKind::Docker).then(|| PathBuf::from(SERVER_UPDATE_DIR)));
    let facts = read_host_facts(dir.as_deref());
    let pending = read_pending_update(data_dir);

    let mut out = Obj::new();
    out.insert(
        "current".to_owned(),
        Value::String(SERVER_VERSION.to_owned()),
    );
    out.insert("available".to_owned(), Value::Bool(false));
    out.insert("activeTurns".to_owned(), json!(active_turns));

    if matches!(install, InstallKind::Desktop | InstallKind::Managed) {
        out.insert("mode".to_owned(), Value::String("none".to_owned()));
        return (Value::Object(out), "none".to_owned(), false);
    }

    let runner = if install == InstallKind::Docker && facts.writable {
        facts.runner.as_ref()
    } else {
        None
    };

    let run = pending.as_ref().and_then(|p| {
        let mut base = Obj::new();
        base.insert("from".to_owned(), Value::String(p.from.clone()));
        base.insert("at".to_owned(), json!(p.at));
        if let Some(last) = &facts.last
            && last.run > p.baseline
        {
            if last.state == "running" {
                if now_ms - last.at < RUNNING_FOR_MS {
                    base.insert("outcome".to_owned(), Value::String("running".to_owned()));
                } else {
                    base.insert(
                        "outcome".to_owned(),
                        Value::String("not-changed".to_owned()),
                    );
                    base.insert("reason".to_owned(), Value::String("failed".to_owned()));
                }
                return Some(Value::Object(base));
            }
            if now_ms - last.at > SHOWN_FOR_MS {
                return None;
            }
            base.insert("to".to_owned(), Value::String(SERVER_VERSION.to_owned()));
            if let Some(v) = &last.version {
                base.insert("target".to_owned(), Value::String(v.clone()));
            }
            if let Some(d) = &last.detail {
                base.insert("detail".to_owned(), Value::String(d.clone()));
            }
            match last.result.as_deref() {
                Some("updated") => {
                    let outcome = if p.from == SERVER_VERSION {
                        "unchanged"
                    } else {
                        "updated"
                    };
                    base.insert("outcome".to_owned(), Value::String(outcome.to_owned()));
                }
                Some(r @ ("rolled-back" | "rollback-failed")) => {
                    base.insert("outcome".to_owned(), Value::String(r.to_owned()));
                }
                other => {
                    base.insert(
                        "outcome".to_owned(),
                        Value::String("not-changed".to_owned()),
                    );
                    base.insert(
                        "reason".to_owned(),
                        Value::String(other.unwrap_or("failed").to_owned()),
                    );
                }
            }
            return Some(Value::Object(base));
        }
        if now_ms - p.at < START_WAIT_MS {
            base.insert("outcome".to_owned(), Value::String("requested".to_owned()));
            Some(Value::Object(base))
        } else if now_ms - p.at > SHOWN_FOR_MS {
            None
        } else {
            base.insert(
                "outcome".to_owned(),
                Value::String("not-started".to_owned()),
            );
            Some(Value::Object(base))
        }
    });

    let retry_at = pending
        .as_ref()
        .filter(|p| now_ms - p.at < REQUEST_GAP_MS)
        .map(|p| p.at + REQUEST_GAP_MS);

    let has_dir = dir.is_some();
    if let Some(r) = runner {
        if !r.release {
            if let Some(rv) = run {
                out.insert("run".to_owned(), rv);
            }
            if let Some(ra) = retry_at {
                out.insert("retryAt".to_owned(), json!(ra));
            }
            out.insert("mode".to_owned(), Value::String("command".to_owned()));
            out.insert("why".to_owned(), Value::String("unreleased".to_owned()));
            out.insert(
                "command".to_owned(),
                Value::String(format!("cd {} && sudo ./update.sh", r.dir)),
            );
            return (Value::Object(out), "command".to_owned(), has_dir);
        }
        if follows_stable {
            out.insert(
                "command".to_owned(),
                Value::String(format!("cd {} && sudo ./update.sh", r.dir)),
            );
            out.insert(
                "rollback".to_owned(),
                Value::String(format!("cd {} && sudo ./update.sh --rollback", r.dir)),
            );
            out.insert(
                "logs".to_owned(),
                Value::String(format!(
                    "cd {} && sudo docker compose logs --tail 50 omb",
                    r.dir
                )),
            );
            out.insert(
                "setup".to_owned(),
                Value::String(format!("cd {} && sudo ./update-runner.sh --install", r.dir)),
            );
            if let Some(rv) = run {
                out.insert("run".to_owned(), rv);
            }
            if let Some(ra) = retry_at {
                out.insert("retryAt".to_owned(), json!(ra));
            }
            let mode = if r.held { "held" } else { "button" };
            out.insert("mode".to_owned(), Value::String(mode.to_owned()));
            return (Value::Object(out), mode.to_owned(), has_dir);
        }
    }

    if let Some(rv) = run {
        out.insert("run".to_owned(), rv);
    }
    if let Some(ra) = retry_at {
        out.insert("retryAt".to_owned(), json!(ra));
    }
    out.insert("mode".to_owned(), Value::String("command".to_owned()));
    if let Some((cmd, _)) = update_command(install, env) {
        out.insert("command".to_owned(), Value::String(cmd));
    }
    (Value::Object(out), "command".to_owned(), has_dir)
}

// ============================================================================
// Announcements & Release Notes (`server/announcements/feed.ts`, `release-notes.ts`)
// ============================================================================

const BUNDLED_ANNOUNCEMENTS_JSON: &str = include_str!("routes/announcements_bundled.json");
const BUNDLED_RELEASES_JSON: &str = include_str!("routes/releases_bundled.json");
const ANNOUNCEMENTS_MAX_BYTES: u64 = 64 * 1024;
const RELEASES_MAX_BYTES: u64 = 128 * 1024;
const MAX_ANNOUNCEMENT_CARDS: usize = 20;
const MAX_RELEASE_ENTRIES: usize = 20;

fn parse_iso_ms(text: &str) -> Option<i64> {
    match js_date::parse(text) {
        Parsed::Ms(ms) if ms.is_finite() => Some(ms as i64),
        _ => None,
    }
}

fn version_parts(v: &str) -> Option<[u32; 3]> {
    let core = trim(v).split(['-', '+']).next()?;
    let mut it = core.split('.');
    let (Some(a), Some(b), Some(c), None) = (it.next(), it.next(), it.next(), it.next()) else {
        return None;
    };
    if [a, b, c]
        .iter()
        .any(|p| p.is_empty() || p.len() > 6 || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some([a.parse().ok()?, b.parse().ok()?, c.parse().ok()?])
}

fn read_cached_feed(path: &Path, max_bytes: u64) -> Option<Value> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes * 2 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let raw: Value = serde_json::from_str(&text).ok()?;
    raw.as_object()?.get("feed").cloned()
}

fn parse_announcements_feed(raw: &Value) -> Option<(String, Vec<Value>)> {
    let obj = raw.as_object()?;
    if obj.get("version") != Some(&json!(1)) {
        return None;
    }
    let updated_at = obj.get("updatedAt")?.as_str()?;
    let _ = parse_iso_ms(updated_at)?;
    let cards = obj.get("cards")?.as_array()?;
    let mut kept = Vec::new();
    let mut seen = HashSet::new();
    for card in cards.iter().take(MAX_ANNOUNCEMENT_CARDS) {
        let Some(cobj) = card.as_object() else {
            continue;
        };
        let Some(id) = cobj.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(ends) = cobj.get("ends").and_then(Value::as_str) else {
            continue;
        };
        if parse_iso_ms(ends).is_none() || !seen.insert(id.to_owned()) {
            continue;
        }
        kept.push(card.clone());
    }
    Some((updated_at.to_owned(), kept))
}

fn parse_releases_feed(raw: &Value) -> Option<(String, Vec<Value>)> {
    let obj = raw.as_object()?;
    if obj.get("version") != Some(&json!(1)) {
        return None;
    }
    let updated_at = obj.get("updatedAt")?.as_str()?;
    let _ = parse_iso_ms(updated_at)?;
    let releases = obj.get("releases")?.as_array()?;
    let mut kept: Vec<(String, Value)> = Vec::new();
    let mut seen = HashSet::new();
    for entry in releases {
        let Some(eobj) = entry.as_object() else {
            continue;
        };
        let Some(ver) = eobj.get("version").and_then(Value::as_str) else {
            continue;
        };
        let Some(date) = eobj.get("date").and_then(Value::as_str) else {
            continue;
        };
        let Some(sections) = eobj.get("sections").and_then(Value::as_array) else {
            continue;
        };
        if version_parts(ver).is_none()
            || parse_iso_ms(date).is_none()
            || sections.is_empty()
            || !seen.insert(ver.to_owned())
        {
            continue;
        }
        let mut clean = Obj::new();
        clean.insert("version".to_owned(), Value::String(ver.to_owned()));
        clean.insert("date".to_owned(), Value::String(date.to_owned()));
        clean.insert("sections".to_owned(), Value::Array(sections.clone()));
        kept.push((ver.to_owned(), Value::Object(clean)));
    }
    kept.sort_by_key(|(a, _)| std::cmp::Reverse(version_parts(a)));
    let list = kept
        .into_iter()
        .take(MAX_RELEASE_ENTRIES)
        .map(|(_, v)| v)
        .collect();
    Some((updated_at.to_owned(), list))
}

/// Offline `GET /api/announcements` response (`server/routes/announcements.ts:15-18`).
pub fn announcements_response(data_dir: &Path, disabled: bool, now_ms: i64) -> Value {
    if disabled {
        return json!({ "cards": [], "disabled": true });
    }
    let bundled_ann: Value =
        serde_json::from_str(BUNDLED_ANNOUNCEMENTS_JSON).unwrap_or_else(|_| json!({}));
    let (mut updated_at, mut cards) = parse_announcements_feed(&bundled_ann)
        .unwrap_or_else(|| ("1970-01-01T00:00:00Z".to_owned(), Vec::new()));
    let ann_cache = data_dir.join("providers/announcements/announcements.json");
    if let Some(cached_val) = read_cached_feed(&ann_cache, ANNOUNCEMENTS_MAX_BYTES)
        && let Some((c_updated, c_cards)) = parse_announcements_feed(&cached_val)
        && parse_iso_ms(&c_updated) >= parse_iso_ms(&updated_at)
    {
        updated_at = c_updated;
        cards = c_cards;
    }
    let live_cards: Vec<Value> = cards
        .into_iter()
        .filter(|card| {
            card.get("ends")
                .and_then(Value::as_str)
                .and_then(parse_iso_ms)
                .is_some_and(|ends_ms| ends_ms > now_ms)
        })
        .collect();

    let bundled_rel: Value =
        serde_json::from_str(BUNDLED_RELEASES_JSON).unwrap_or_else(|_| json!({}));
    let (rel_updated_at, mut releases) = parse_releases_feed(&bundled_rel)
        .unwrap_or_else(|| ("1970-01-01T00:00:00Z".to_owned(), Vec::new()));
    let rel_cache = data_dir.join("providers/announcements/releases.json");
    if let Some(cached_val) = read_cached_feed(&rel_cache, RELEASES_MAX_BYTES)
        && let Some((c_updated, c_releases)) = parse_releases_feed(&cached_val)
        && parse_iso_ms(&c_updated) >= parse_iso_ms(&rel_updated_at)
    {
        releases = c_releases;
    }

    let mut out = Obj::new();
    out.insert("cards".to_owned(), Value::Array(live_cards));
    out.insert("updatedAt".to_owned(), Value::String(updated_at));
    out.insert("releases".to_owned(), Value::Array(releases));
    Value::Object(out)
}

// ============================================================================
// Decisions & Admin Activity (`server/decision-log.ts`, `server/admin-activity.ts`)
// ============================================================================

pub const DEFAULT_DECISION_RETENTION_DAYS: i64 = 180;
pub const MAX_DECISION_RETENTION_DAYS: i64 = 3_650;

pub fn decision_retention_days(cfg: &Obj, env: &HashMap<String, String>) -> i64 {
    if let Some(raw) = env.get("OMB_DECISION_RETENTION_DAYS").map(|s| trim(s))
        && !raw.is_empty()
        && let Ok(n) = raw.parse::<i64>()
        && (1..=MAX_DECISION_RETENTION_DAYS).contains(&n)
    {
        return n;
    }
    if let Some(n) = cfg
        .get("decisions")
        .and_then(Value::as_object)
        .and_then(|d| d.get("retentionDays"))
        .and_then(Value::as_i64)
        && (1..=MAX_DECISION_RETENTION_DAYS).contains(&n)
    {
        return n;
    }
    DEFAULT_DECISION_RETENTION_DAYS
}

fn is_month_ndjson(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".ndjson")?;
    let bytes = stem.as_bytes();
    if bytes.len() == 7
        && bytes[4] == b'-'
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
    {
        Some(stem)
    } else {
        None
    }
}

fn is_decision_row(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    obj.get("at").is_some_and(Value::is_string)
        && obj.get("threadId").is_some_and(Value::is_string)
        && obj.get("decision").is_some_and(Value::is_string)
        && obj.get("source").is_some_and(Value::is_string)
}

fn read_ndjson_rows(path: &Path, predicate: fn(&Value) -> bool) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for line in text.split('\n') {
        if line.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(line)
            && predicate(&value)
        {
            rows.push(value);
        }
    }
    rows
}

fn decision_sources(data_dir: &Path) -> Vec<PathBuf> {
    let dec_dir = data_dir.join("decisions");
    let mut months: Vec<String> = fs::read_dir(&dec_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| is_month_ndjson(name).is_some())
        .collect();
    months.sort();
    let mut out = Vec::with_capacity(2 + months.len());
    out.push(data_dir.join("decisions.ndjson.1"));
    out.push(data_dir.join("decisions.ndjson"));
    for name in months {
        out.push(dec_dir.join(name));
    }
    out
}

/// `readDecisions(dataDir, limit)` (`server/decision-log.ts:218-228`).
pub fn read_decisions(data_dir: &Path, limit: usize) -> Vec<Value> {
    let files = decision_sources(data_dir);
    let mut chunks: Vec<Vec<Value>> = Vec::new();
    let mut count = 0usize;
    for file in files.iter().rev() {
        if count >= limit {
            break;
        }
        let rows = read_ndjson_rows(file, is_decision_row);
        count += rows.len();
        chunks.push(rows);
    }
    chunks.reverse();
    let mut all: Vec<Value> = chunks.into_iter().flatten().collect();
    if all.len() > limit {
        all.drain(0..all.len() - limit);
    }
    all
}

/// `readDecisionRange(dataDir, range)` (`server/decision-log.ts:230-245`).
pub fn read_decision_range(data_dir: &Path, range: Range) -> Vec<Value> {
    let first = month_key(range.from);
    let last = month_key(range.to);
    let mut rows = Vec::new();
    for file in decision_sources(data_dir) {
        if let Some(name) = file.file_name().and_then(|s| s.to_str())
            && let Some(month) = is_month_ndjson(name)
            && (month < first.as_str() || month > last.as_str())
        {
            continue;
        }
        for row in read_ndjson_rows(&file, is_decision_row) {
            if let Some(at) = row.get("at").and_then(Value::as_str).and_then(parse_iso_ms)
                && at >= range.from
                && at <= range.to
            {
                rows.push(row);
            }
        }
    }
    rows
}

pub fn actor_label(actor: Option<&Value>) -> String {
    let Some(obj) = actor.and_then(Value::as_object) else {
        return String::new();
    };
    match obj.get("kind").and_then(Value::as_str) {
        Some("loopback") => "This computer".to_owned(),
        Some("worker") => "Local service".to_owned(),
        _ => obj
            .get("email")
            .and_then(Value::as_str)
            .or_else(|| obj.get("label").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned(),
    }
}

pub fn admin_actor_label(actor: Option<&Value>) -> String {
    if actor
        .and_then(Value::as_object)
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
        == Some("cli")
    {
        return "Command line".to_owned();
    }
    actor_label(actor)
}

fn non_empty_str<'a>(obj: &'a Obj, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// `decisionsCsv(rows)` (`server/decision-log.ts:255-275`).
pub fn decisions_csv(rows: &[Value]) -> String {
    let mut lines = vec![
        "time,decision,source,bot,tool,summary,rule,unattended,answered_by,thread,request"
            .to_owned(),
    ];
    for raw in rows {
        let clean = redact_secrets(raw, 0);
        let Some(obj) = clean.as_object() else {
            continue;
        };
        let at = obj.get("at").and_then(Value::as_str).unwrap_or("");
        let decision = obj.get("decision").and_then(Value::as_str).unwrap_or("");
        let source = obj.get("source").and_then(Value::as_str).unwrap_or("");
        let bot = non_empty_str(obj, "botName")
            .or_else(|| non_empty_str(obj, "botId"))
            .unwrap_or("");
        let tool = obj.get("tool").and_then(Value::as_str).unwrap_or("");
        let summary = obj.get("summary").and_then(Value::as_str).unwrap_or("");
        let rule = obj.get("rule").and_then(Value::as_str).unwrap_or("");
        let unattended = if obj.get("unattended").and_then(Value::as_bool) == Some(true) {
            "yes"
        } else {
            ""
        };
        let label = actor_label(obj.get("actor"));
        let answered_by = match non_empty_str(obj, "via") {
            Some("call") => format!("{label} (by voice)"),
            Some(_) => format!("{label} (by reaction)"),
            None => label,
        };
        let thread = obj.get("threadId").and_then(Value::as_str).unwrap_or("");
        let request = obj.get("requestId").and_then(Value::as_str).unwrap_or("");
        let cells = [
            at,
            decision,
            source,
            bot,
            tool,
            summary,
            rule,
            unattended,
            answered_by.as_str(),
            thread,
            request,
        ];
        lines.push(
            cells
                .into_iter()
                .map(|c| csv_cell(Some(c)))
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    format!("{}\n", lines.join("\n"))
}

pub const ADMIN_ACTIVITY_CATEGORIES: &[&str] = &[
    "config",
    "people",
    "session",
    "webhook",
    "bot-api",
    "mcp",
    "engine",
    "bot",
    "budget",
    "visibility",
];

pub fn parse_activity_what(raw: Option<&str>) -> Option<&'static str> {
    let Some(value) = raw.filter(|s| !s.is_empty()) else {
        return Some("all");
    };
    match value {
        "all" => Some("all"),
        "approvals" => Some("approvals"),
        "decisions" => Some("decisions"),
        other => ADMIN_ACTIVITY_CATEGORIES
            .iter()
            .copied()
            .find(|cat| *cat == other),
    }
}

fn is_admin_action_row(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    obj.get("at").is_some_and(Value::is_string)
        && obj.get("category").is_some_and(Value::is_string)
        && obj.get("action").is_some_and(Value::is_string)
        && obj.get("actor").is_some_and(Value::is_object)
}

/// `readAdminActivityRange(dataDir, range)` (`server/admin-activity.ts:317-338`).
pub fn read_admin_activity_range(data_dir: &Path, range: Range) -> Vec<Value> {
    let dir = data_dir.join("admin-activity");
    let mut months: Vec<String> = fs::read_dir(&dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| is_month_ndjson(name).is_some())
        .collect();
    months.sort();
    let first = month_key(range.from);
    let last = month_key(range.to);
    let mut rows = Vec::new();
    for name in months {
        let Some(month) = is_month_ndjson(&name) else {
            continue;
        };
        if month < first.as_str() || month > last.as_str() {
            continue;
        }
        for row in read_ndjson_rows(&dir.join(&name), is_admin_action_row) {
            if let Some(at) = row.get("at").and_then(Value::as_str).and_then(parse_iso_ms)
                && at >= range.from
                && at <= range.to
            {
                rows.push(row);
            }
        }
    }
    rows
}

fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `activityEntries(decisions, actions, { what, who })` (`server/admin-activity.ts:384-427`).
pub fn activity_entries(
    decisions: &[Value],
    actions: &[Value],
    what: &str,
    who_raw: &str,
) -> Vec<Value> {
    let who = trim(who_raw).to_lowercase();
    let mut entries: Vec<Value> = Vec::new();
    for row in decisions {
        let Some(robj) = row.as_object() else {
            continue;
        };
        let source = robj.get("source").and_then(Value::as_str).unwrap_or("");
        let want =
            what == "decisions" || ((what == "all" || what == "approvals") && source == "user");
        if !want {
            continue;
        }
        let clean_val = redact_secrets(row, 0);
        let Some(clean) = clean_val.as_object() else {
            continue;
        };
        let mut entry = Obj::new();
        entry.insert("type".to_owned(), Value::String("approval".to_owned()));
        entry.insert(
            "at".to_owned(),
            clean
                .get("at")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        let who_label = clean
            .get("actor")
            .filter(|v| js_truthy(v))
            .map(|v| actor_label(Some(v)))
            .unwrap_or_default();
        entry.insert("who".to_owned(), Value::String(who_label));
        entry.insert(
            "what".to_owned(),
            clean
                .get("decision")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        entry.insert(
            "source".to_owned(),
            clean
                .get("source")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        if let Some(bot) = non_empty_str(clean, "botName").or_else(|| non_empty_str(clean, "botId"))
        {
            entry.insert("bot".to_owned(), Value::String(bot.to_owned()));
        }
        if let Some(tool) = non_empty_str(clean, "tool") {
            entry.insert("tool".to_owned(), Value::String(tool.to_owned()));
        }
        if let Some(summary) = non_empty_str(clean, "summary") {
            entry.insert("summary".to_owned(), Value::String(summary.to_owned()));
            if let Some(code) = clean.get("summaryCode") {
                entry.insert("summaryCode".to_owned(), code.clone());
            }
            if let Some(params) = clean.get("summaryParams") {
                entry.insert("summaryParams".to_owned(), params.clone());
            }
        }
        entry.insert(
            "threadId".to_owned(),
            clean
                .get("threadId")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        if let Some(req_id) = non_empty_str(clean, "requestId") {
            entry.insert("requestId".to_owned(), Value::String(req_id.to_owned()));
        }
        entries.push(Value::Object(entry));
    }

    if what != "approvals" && what != "decisions" {
        for row in actions {
            let Some(robj) = row.as_object() else {
                continue;
            };
            let category = robj.get("category").and_then(Value::as_str).unwrap_or("");
            if what != "all" && category != what {
                continue;
            }
            let mut entry = Obj::new();
            entry.insert("type".to_owned(), Value::String("admin".to_owned()));
            entry.insert(
                "at".to_owned(),
                robj.get("at")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            entry.insert(
                "who".to_owned(),
                Value::String(admin_actor_label(robj.get("actor"))),
            );
            entry.insert("what".to_owned(), Value::String(category.to_owned()));
            entry.insert(
                "action".to_owned(),
                robj.get("action")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            if let Some(target) = robj.get("target").filter(|v| js_truthy(v)) {
                entry.insert("target".to_owned(), target.clone());
            }
            if let Some(changed) = robj.get("changed").filter(|v| js_truthy(v)) {
                entry.insert("changed".to_owned(), changed.clone());
            }
            if let Some(before) = robj.get("before").filter(|v| js_truthy(v)) {
                entry.insert("before".to_owned(), before.clone());
            }
            if let Some(after) = robj.get("after").filter(|v| js_truthy(v)) {
                entry.insert("after".to_owned(), after.clone());
            }
            entries.push(Value::Object(entry));
        }
    }

    if !who.is_empty() {
        entries.retain(|entry| {
            entry
                .get("who")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase()
                .contains(&who)
        });
    }

    entries.sort_by(|a, b| {
        let at_a = a.get("at").and_then(Value::as_str).unwrap_or("");
        let at_b = b.get("at").and_then(Value::as_str).unwrap_or("");
        at_b.cmp(at_a)
    });
    entries
}

/// `activityCsv(entries)` (`server/admin-activity.ts:430-447`).
pub fn activity_csv(entries: &[Value]) -> String {
    let mut lines = vec![
        "time,type,who,what,action,target,changed,before,after,bot,tool,summary,thread".to_owned(),
    ];
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let at = obj.get("at").and_then(Value::as_str).unwrap_or("");
        let who = obj.get("who").and_then(Value::as_str).unwrap_or("");
        let what = obj.get("what").and_then(Value::as_str).unwrap_or("");
        if kind == "approval" {
            let source = obj.get("source").and_then(Value::as_str).unwrap_or("");
            let bot = obj.get("bot").and_then(Value::as_str).unwrap_or("");
            let tool = obj.get("tool").and_then(Value::as_str).unwrap_or("");
            let summary = obj.get("summary").and_then(Value::as_str).unwrap_or("");
            let thread = obj.get("threadId").and_then(Value::as_str).unwrap_or("");
            let cells = [
                at, "approval", who, what, source, "", "", "", "", bot, tool, summary, thread,
            ];
            lines.push(
                cells
                    .into_iter()
                    .map(|c| csv_cell(Some(c)))
                    .collect::<Vec<_>>()
                    .join(","),
            );
        } else {
            let action = obj.get("action").and_then(Value::as_str).unwrap_or("");
            let target = obj
                .get("target")
                .and_then(Value::as_object)
                .and_then(|t| {
                    t.get("name")
                        .and_then(Value::as_str)
                        .or_else(|| t.get("id").and_then(Value::as_str))
                        .or_else(|| t.get("kind").and_then(Value::as_str))
                })
                .unwrap_or("");
            let changed = obj
                .get("changed")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            let before = obj
                .get("before")
                .filter(|v| js_truthy(v))
                .map(stringify_raw)
                .unwrap_or_default();
            let after = obj
                .get("after")
                .filter(|v| js_truthy(v))
                .map(stringify_raw)
                .unwrap_or_default();
            let cells = [
                at,
                "admin",
                who,
                what,
                action,
                target,
                changed.as_str(),
                before.as_str(),
                after.as_str(),
                "",
                "",
                "",
                "",
            ];
            lines.push(
                cells
                    .into_iter()
                    .map(|c| csv_cell(Some(c)))
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
    }
    format!("{}\n", lines.join("\n"))
}

// ============================================================================
// Thread Events (`server/thread-events.ts`)
// ============================================================================

const THREAD_EVENTS_DEFAULT_LIMIT: usize = 300;
const THREAD_EVENTS_MAX_LIMIT: usize = 2000;
const READ_CHUNK: usize = 64 * 1024;
const MAX_TAIL_BYTES: usize = 8 * 1024 * 1024;

fn string_or_missing(obj: &Obj, key: &str) -> bool {
    match obj.get(key) {
        None => true,
        Some(v) => v.is_string(),
    }
}

fn string_or_null_or_missing(obj: &Obj, key: &str) -> bool {
    match obj.get(key) {
        None | Some(Value::Null) => true,
        Some(v) => v.is_string(),
    }
}

fn number_or_null_or_missing(obj: &Obj, key: &str) -> bool {
    match obj.get(key) {
        None | Some(Value::Null) => true,
        Some(v) => v.is_number(),
    }
}

fn strings_or_missing(obj: &Obj, key: &str) -> bool {
    match obj.get(key) {
        None => true,
        Some(Value::Array(arr)) => arr.iter().all(Value::is_string),
        Some(_) => false,
    }
}

fn computer_holder_or_missing(obj: &Obj, key: &str) -> bool {
    match obj.get(key) {
        None => true,
        Some(Value::Object(h)) => {
            h.get("name").is_some_and(Value::is_string) && string_or_missing(h, "task")
        }
        Some(_) => false,
    }
}

fn ask_questions_or_missing(obj: &Obj, key: &str) -> bool {
    match obj.get(key) {
        None => true,
        Some(Value::Array(arr)) => arr.iter().all(|q| {
            q.as_object().is_some_and(|qobj| {
                qobj.get("question").is_some_and(Value::is_string)
                    && qobj
                        .get("options")
                        .and_then(Value::as_array)
                        .is_some_and(|opts| {
                            opts.iter().all(|opt| {
                                opt.as_object()
                                    .is_some_and(|o| o.get("label").is_some_and(Value::is_string))
                            })
                        })
            })
        }),
        Some(_) => false,
    }
}

fn is_integer_value(v: &Value) -> Option<i64> {
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    let f = v.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0 {
        Some(f as i64)
    } else {
        None
    }
}

pub fn is_runtime_event(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    if !obj.get("eventId").is_some_and(Value::is_string)
        || !obj.get("provider").is_some_and(Value::is_string)
        || !obj.get("threadId").is_some_and(Value::is_string)
        || !obj.get("createdAt").is_some_and(Value::is_string)
        || !string_or_missing(obj, "providerInstanceId")
        || !string_or_missing(obj, "turnId")
        || !string_or_missing(obj, "itemId")
        || !string_or_missing(obj, "requestId")
    {
        return false;
    }
    let Some(ev_type) = obj.get("type").and_then(Value::as_str) else {
        return false;
    };
    match ev_type {
        "session.started" => {
            matches!(obj.get("sessionId"), Some(Value::Null | Value::String(_)))
                && string_or_null_or_missing(obj, "model")
        }
        "session.exited" => string_or_missing(obj, "reason"),
        "turn.started" | "context.compacted" => true,
        "turn.retrying" => {
            obj.get("attempt")
                .and_then(is_integer_value)
                .is_some_and(|a| a >= 1)
                && obj
                    .get("delayMs")
                    .and_then(Value::as_f64)
                    .is_some_and(|d| d.is_finite() && d >= 0.0)
                && obj.get("reason").is_some_and(Value::is_string)
        }
        "turn.completed" => {
            obj.get("ok").is_some_and(Value::is_boolean)
                && string_or_null_or_missing(obj, "stopReason")
                && number_or_null_or_missing(obj, "cost")
                && strings_or_missing(obj, "denials")
                && match obj.get("usage") {
                    None => true,
                    Some(Value::Object(u)) => {
                        u.get("input").is_some_and(Value::is_number)
                            && u.get("output").is_some_and(Value::is_number)
                    }
                    Some(_) => false,
                }
        }
        "turn.wait_started" => {
            obj.get("resource").is_some_and(Value::is_string)
                && computer_holder_or_missing(obj, "holder")
        }
        "cap.exhausted" => {
            obj.get("handoffPath")
                .and_then(Value::as_str)
                .is_some_and(|s| !trim(s).is_empty())
                && obj.get("reason").and_then(Value::as_str) == Some("cap")
        }
        "turn.wait_ended" => {
            obj.get("resource").is_some_and(Value::is_string)
                && computer_holder_or_missing(obj, "holder")
                && obj
                    .get("waitedMs")
                    .and_then(Value::as_f64)
                    .is_some_and(|w| w.is_finite() && w >= 0.0)
                && matches!(
                    obj.get("outcome").and_then(Value::as_str),
                    Some("acquired" | "gave_up" | "parked" | "stopped")
                )
        }
        "item.started" => {
            matches!(
                obj.get("itemType").and_then(Value::as_str),
                Some("tool" | "reasoning")
            ) && string_or_missing(obj, "title")
        }
        "item.updated" => {
            matches!(
                obj.get("itemType").and_then(Value::as_str),
                Some("tool" | "reasoning")
            ) && number_or_null_or_missing(obj, "tokens")
        }
        "item.completed" => match obj.get("itemType").and_then(Value::as_str) {
            Some("assistant_text") => obj.get("text").is_some_and(Value::is_string),
            Some("tool") => obj.get("ok").is_some_and(Value::is_boolean),
            _ => false,
        },
        "content.delta" => {
            matches!(
                obj.get("streamKind").and_then(Value::as_str),
                Some("assistant_text" | "reasoning_text")
            ) && obj.get("delta").is_some_and(Value::is_string)
        }
        "request.opened" => {
            matches!(
                obj.get("requestType").and_then(Value::as_str),
                Some("permission" | "question")
            ) && obj.get("tool").is_some_and(Value::is_string)
                && obj.get("summary").is_some_and(Value::is_string)
                && strings_or_missing(obj, "choices")
                && ask_questions_or_missing(obj, "questions")
                && matches!(obj.get("origin"), None | Some(Value::String(_)))
                && obj
                    .get("origin")
                    .and_then(Value::as_str)
                    .is_none_or(|o| matches!(o, "tool" | "output"))
        }
        "request.resolved" => {
            matches!(
                obj.get("behavior").and_then(Value::as_str),
                Some("allow" | "deny" | "answer")
            ) && matches!(
                obj.get("source").and_then(Value::as_str),
                Some("user" | "auto" | "timeout" | "system" | "unavailable" | "peer")
            )
        }
        "thread.token-usage.updated" => {
            obj.get("input").is_some_and(Value::is_number)
                && obj.get("output").is_some_and(Value::is_number)
        }
        "runtime.notice" => obj.get("message").is_some_and(Value::is_string),
        "context.summarizing" => obj.get("active").is_some_and(Value::is_boolean),
        "runtime.error" => {
            obj.get("message").is_some_and(Value::is_string)
                && matches!(obj.get("setup"), None | Some(Value::Bool(_)))
                && matches!(obj.get("claudeUpdate"), None | Some(Value::Bool(_)))
        }
        _ => false,
    }
}

pub fn is_native_record(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    obj.get("at").is_some_and(Value::is_string)
        && matches!(obj.get("dir").and_then(Value::as_str), Some("in" | "out"))
        && obj.get("source").is_some_and(Value::is_string)
        && obj.contains_key("msg")
}

fn count_non_empty_lines(file: &mut File, size: u64) -> usize {
    if file.seek(SeekFrom::Start(0)).is_err() {
        return 0;
    }
    let mut complete = 0usize;
    let mut trailing = false;
    let mut offset = 0u64;
    let mut buf = vec![0u8; READ_CHUNK];
    while offset < size {
        let to_read = (size - offset).min(READ_CHUNK as u64) as usize;
        let Ok(read) = file.read(&mut buf[..to_read]) else {
            break;
        };
        if read == 0 {
            break;
        }
        for &byte in &buf[..read] {
            if byte == b'\n' {
                if trailing {
                    complete += 1;
                }
                trailing = false;
            } else if byte != b'\r' {
                trailing = true;
            }
        }
        offset += read as u64;
    }
    complete + usize::from(trailing)
}

fn parse_recent(
    text: &str,
    include_first: bool,
    limit: usize,
    valid: fn(&Value) -> bool,
) -> Vec<Value> {
    let mut iter = text.split('\n');
    if !include_first {
        let _ = iter.next();
    }
    let mut out = Vec::new();
    for raw in iter {
        if raw.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(raw)
            && valid(&value)
        {
            out.push(value);
        }
    }
    if out.len() > limit {
        out.drain(0..out.len() - limit);
    }
    out
}

pub fn read_recent_lines(
    path: &Path,
    limit: usize,
    valid: fn(&Value) -> bool,
) -> (Vec<Value>, usize) {
    let Ok(mut file) = File::open(path) else {
        return (Vec::new(), 0);
    };
    let Ok(meta) = file.metadata() else {
        return (Vec::new(), 0);
    };
    let size = meta.len();
    let total = count_non_empty_lines(&mut file, size);
    let mut position = size;
    let mut bytes: Vec<u8> = Vec::new();
    let mut lines: Vec<Value> = Vec::new();
    while position > 0 && bytes.len() < MAX_TAIL_BYTES {
        let remaining = (MAX_TAIL_BYTES - bytes.len()) as u64;
        let step = (READ_CHUNK as u64).min(remaining);
        let start = position.saturating_sub(step);
        let len = (position - start) as usize;
        if file.seek(SeekFrom::Start(start)).is_err() {
            break;
        }
        let mut chunk = vec![0u8; len];
        let Ok(read) = file.read(&mut chunk) else {
            break;
        };
        if read == 0 {
            break;
        }
        chunk.truncate(read);
        chunk.extend_from_slice(&bytes);
        bytes = chunk;
        position = start;
        let text = String::from_utf8_lossy(&bytes);
        if position == 0 || text.as_bytes().iter().filter(|&&b| b == b'\n').count() >= limit {
            lines = parse_recent(&text, position == 0, limit, valid);
            if lines.len() >= limit || position == 0 {
                break;
            }
        }
    }
    if lines.is_empty() && !bytes.is_empty() {
        let text = String::from_utf8_lossy(&bytes);
        lines = parse_recent(&text, position == 0, limit, valid);
    }
    (lines, total)
}

fn resolve_path_like_node(raw: &str) -> String {
    let p = Path::new(raw);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(p)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out.to_string_lossy().into_owned()
}

/// `readThreadEvents({ eventsDir, nativeDir, threadId, limit })` (`server/thread-events.ts:246-274`).
pub fn read_thread_events(
    events_dir: &Path,
    native_dir: &Path,
    thread_id: &str,
    limit: Option<usize>,
) -> Value {
    let limit = limit
        .unwrap_or(THREAD_EVENTS_DEFAULT_LIMIT)
        .clamp(1, THREAD_EVENTS_MAX_LIMIT);
    let (runtime_lines, runtime_total) = read_recent_lines(
        &events_dir.join(format!("{thread_id}.ndjson")),
        limit,
        is_runtime_event,
    );
    let (native_lines, native_total) = read_recent_lines(
        &native_dir.join(format!("{thread_id}.ndjson")),
        limit,
        is_native_record,
    );

    let mut merged: Vec<Value> = Vec::with_capacity(runtime_lines.len() + native_lines.len());
    for mut data in runtime_lines {
        let at = data
            .get("createdAt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if data.get("type").and_then(Value::as_str) == Some("cap.exhausted")
            && let Some(obj) = data.as_object_mut()
            && let Some(hp) = obj.get("handoffPath").and_then(Value::as_str)
        {
            obj.insert(
                "handoffPath".to_owned(),
                Value::String(resolve_path_like_node(hp)),
            );
        }
        let mut entry = Obj::new();
        entry.insert("kind".to_owned(), Value::String("runtime".to_owned()));
        entry.insert("at".to_owned(), Value::String(at));
        entry.insert("data".to_owned(), data);
        merged.push(Value::Object(entry));
    }
    for data in native_lines {
        let at = data
            .get("at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut entry = Obj::new();
        entry.insert("kind".to_owned(), Value::String("native".to_owned()));
        entry.insert("at".to_owned(), Value::String(at));
        entry.insert("data".to_owned(), data);
        merged.push(Value::Object(entry));
    }
    merged.sort_by(|a, b| {
        let at_a = a.get("at").and_then(Value::as_str).unwrap_or("");
        let at_b = b.get("at").and_then(Value::as_str).unwrap_or("");
        at_a.cmp(at_b)
    });

    json!({
        "entries": merged,
        "total": {
            "runtime": runtime_total,
            "native": native_total,
        }
    })
}

// ============================================================================
// Bot Activity (`server/activity.ts`, `server/agents-bridge-names.ts`)
// ============================================================================

const DECISION_SCAN: usize = 20_000;
const EVENTS_PER_THREAD: usize = 2_000;
const MATCH_BEFORE_MS: i64 = 5_000;
const MATCH_AFTER_MS: i64 = 30_000;

const CATALOG_TOOL_NAMES: &[&str] = &[
    "app_settings",
    "assignment_status",
    "attach_file",
    "burst",
    "cancel_wait",
    "check_back",
    "close_thread",
    "coordinate_bots",
    "create_bot",
    "create_options_card",
    "create_room",
    "create_trigger",
    "decide",
    "delete_trigger",
    "extract",
    "fill_login",
    "list_bots",
    "list_models",
    "list_room_targets",
    "list_rooms",
    "list_shared_computers",
    "list_team_library",
    "list_team_setup",
    "list_threads",
    "list_trigger_events",
    "list_triggers",
    "list_unread_notifications",
    "list_waits",
    "manage_room",
    "manage_trigger",
    "mark_notifications_read",
    "mcp_server",
    "memory_log",
    "memory_update",
    "message_person",
    "post_to_room",
    "post_to_thread",
    "propose_bot_deletion",
    "propose_model",
    "propose_profile",
    "propose_team_memory",
    "propose_team_setup",
    "publish_page",
    "rename_thread",
    "report_bug",
    "request_credential",
    "request_sign_in",
    "research_call",
    "research_endpoint",
    "research_search",
    "retry_thread",
    "select_computer",
    "send_voice_note",
    "session_read",
    "session_search",
    "share",
    "shared_computer",
    "show_html",
    "show_widget",
    "skill_manage",
    "skills_list",
    "start_thread",
    "tool_result_read",
    "trigger",
    "trigger_info",
    "unpublish_page",
    "update_html",
    "update_widget",
    "usage_limits",
    "vm_exec",
    "wait_until",
    "what_changed",
    "x_post",
    "x_profile",
    "x_search",
    "x_user_posts",
];

fn humanize(raw: &str) -> String {
    let mut spaced = String::with_capacity(raw.len() + 8);
    let chars: Vec<char> = raw.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if ch == '_' {
            spaced.push(' ');
            continue;
        }
        if i > 0
            && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit())
            && ch.is_ascii_uppercase()
        {
            spaced.push(' ');
        }
        spaced.push(ch);
    }
    let collapsed = spaced
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let mut it = collapsed.chars();
    match it.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), it.as_str()),
        None => raw.to_owned(),
    }
}

fn toolkit_name(slug: &str) -> String {
    match slug {
        "GMAIL" => "Gmail".to_owned(),
        "GITHUB" => "GitHub".to_owned(),
        "GOOGLESHEETS" => "Google Sheets".to_owned(),
        "GOOGLECALENDAR" => "Google Calendar".to_owned(),
        "GOOGLEDRIVE" => "Google Drive".to_owned(),
        "GOOGLEDOCS" => "Google Docs".to_owned(),
        "HUBSPOT" => "HubSpot".to_owned(),
        "LINKEDIN" => "LinkedIn".to_owned(),
        "YOUTUBE" => "YouTube".to_owned(),
        "TWITTER" => "X".to_owned(),
        "WHATSAPP" => "WhatsApp".to_owned(),
        "ONEDRIVE" => "OneDrive".to_owned(),
        other => {
            let mut it = other.chars();
            match it.next() {
                Some(first) => format!("{first}{}", it.as_str().to_lowercase()),
                None => String::new(),
            }
        }
    }
}

fn builtin_label(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "Bash" => ("activity.tool.ranCommand", "Ran a command"),
        "Read" => ("activity.tool.readFile", "Read a file"),
        "Edit" => ("activity.tool.editedFile", "Edited a file"),
        "MultiEdit" => ("activity.tool.editedFiles", "Edited files"),
        "Write" => ("activity.tool.wroteFile", "Wrote a file"),
        "Glob" | "Grep" => ("activity.tool.searchedFiles", "Searched files"),
        "LS" => ("activity.tool.listedFolder", "Listed a folder"),
        "WebSearch" => ("activity.tool.searchedWeb", "Searched the web"),
        "WebFetch" => ("activity.tool.fetchedPage", "Fetched a page"),
        "Skill" => ("activity.tool.usedSkill", "Used a skill"),
        "Task" | "Agent" => ("activity.tool.ranSubagent", "Ran a subagent"),
        "AskUserQuestion" => ("activity.tool.askedQuestion", "Asked you a question"),
        "TodoWrite" => ("activity.tool.updatedTasks", "Updated its task list"),
        _ => return None,
    })
}

fn team_action_key(action: &str) -> Option<&'static str> {
    Some(match action {
        "cancel_wait" => "activity.tool.team.cancelWait",
        "delete_trigger" => "activity.tool.team.deleteTrigger",
        "list_waits" => "activity.tool.team.listWaits",
        "wait_until" => "activity.tool.team.waitUntil",
        "check_back" => "activity.tool.team.checkBack",
        "add_mcp_server" => "activity.tool.team.addMcpServer",
        "app_settings" => "activity.tool.team.appSettings",
        "ask_bot" => "activity.tool.team.askBot",
        "assignment_status" => "activity.tool.team.assignmentStatus",
        "attach_file" => "activity.tool.team.attachFile",
        "close_thread" => "activity.tool.team.closeThread",
        "rename_thread" => "activity.tool.team.renameThread",
        "coordinate_bots" => "activity.tool.team.coordinateBots",
        "create_bot" => "activity.tool.team.createBot",
        "create_room" => "activity.tool.team.createRoom",
        "create_trigger" => "activity.tool.team.createTrigger",
        "decide" => "activity.tool.team.decide",
        "delegate_bot" => "activity.tool.team.delegateBot",
        "extract" => "activity.tool.team.extract",
        "what_changed" => "activity.tool.team.whatChanged",
        "fill_login" => "activity.tool.team.fillLogin",
        "find_tool" => "activity.tool.team.findTool",
        "generate_image" => "activity.tool.team.generateImage",
        "edit_image" => "activity.tool.team.editImage",
        "list_bots" => "activity.tool.team.listBots",
        "list_room_targets" => "activity.tool.team.listRoomTargets",
        "list_rooms" => "activity.tool.team.listRooms",
        "list_shared_computers" => "activity.tool.team.listSharedComputers",
        "list_team_library" => "activity.tool.team.listTeamLibrary",
        "list_models" => "activity.tool.team.listModels",
        "list_team_setup" => "activity.tool.team.listTeamSetup",
        "list_threads" => "activity.tool.team.listThreads",
        "list_trigger_events" => "activity.tool.team.listTriggerEvents",
        "list_triggers" => "activity.tool.team.listTriggers",
        "manage_room" => "activity.tool.team.manageRoom",
        "manage_trigger" => "activity.tool.team.manageTrigger",
        "mcp_server" => "activity.tool.team.mcpServer",
        "memory_log" => "activity.tool.team.memoryLog",
        "memory_update" => "activity.tool.team.memoryUpdate",
        "message_person" => "activity.tool.team.messagePerson",
        "post_to_room" => "activity.tool.team.postToRoom",
        "post_to_thread" => "activity.tool.team.postToThread",
        "propose_bot_deletion" => "activity.tool.team.proposeBotDeletion",
        "propose_model" => "activity.tool.team.proposeModel",
        "propose_profile" => "activity.tool.team.proposeProfile",
        "propose_team_memory" => "activity.tool.team.proposeTeamMemory",
        "propose_team_setup" => "activity.tool.team.proposeTeamSetup",
        "check_app_hosting" => "activity.tool.team.checkAppHosting",
        "publish_app" => "activity.tool.team.publishApp",
        "publish_page" => "activity.tool.team.publishPage",
        "raise_escalation" => "activity.tool.team.raiseEscalation",
        "report_bug" => "activity.tool.team.reportBug",
        "request_credential" => "activity.tool.team.requestCredential",
        "request_sign_in" => "activity.tool.team.requestSignIn",
        "retry_thread" => "activity.tool.team.retryThread",
        "select_computer" => "activity.tool.team.selectComputer",
        "send" => "activity.tool.team.send",
        "send_voice_note" => "activity.tool.team.sendVoiceNote",
        "session_read" => "activity.tool.team.sessionRead",
        "session_search" => "activity.tool.team.sessionSearch",
        "share" => "activity.tool.team.share",
        "shared_computer" => "activity.tool.team.sharedComputer",
        "show_html" => "activity.tool.team.showHtml",
        "show_widget" => "activity.tool.team.showWidget",
        "skill_manage" => "activity.tool.team.skillManage",
        "skills_list" => "activity.tool.team.skillsList",
        "start_thread" => "activity.tool.team.startThread",
        "burst" => "activity.tool.team.burst",
        "tool_result_read" => "activity.tool.team.toolResultRead",
        "unpublish_page" => "activity.tool.team.unpublishPage",
        "update_html" => "activity.tool.team.updateHtml",
        "update_widget" => "activity.tool.team.updateWidget",
        "usage_limits" => "activity.tool.team.usageLimits",
        "use_tool" => "activity.tool.team.useTool",
        "vm_exec" => "activity.tool.team.vmExec",
        _ => return None,
    })
}

fn computer_action_key(action: &str) -> Option<&'static str> {
    Some(match action {
        "click" => "activity.tool.computer.click",
        "computer_exec" => "activity.tool.computer.computerExec",
        "drag" => "activity.tool.computer.drag",
        "exec" => "activity.tool.computer.exec",
        "get_screen_size" => "activity.tool.computer.getScreenSize",
        "key_press" => "activity.tool.computer.keyPress",
        "move" => "activity.tool.computer.move",
        "open_url" => "activity.tool.computer.openUrl",
        "screenshot" => "activity.tool.computer.screenshot",
        "scroll" => "activity.tool.computer.scroll",
        "type_text" => "activity.tool.computer.typeText",
        "wait_for" => "activity.tool.computer.waitFor",
        _ => return None,
    })
}

fn app_key_for(app: &str) -> Option<&'static str> {
    match app {
        "Team" => Some("activity.app.team"),
        "Computer" => Some("activity.app.computer"),
        "Research" => Some("activity.app.research"),
        _ => None,
    }
}

fn call_arguments(input: Option<&Value>) -> Option<Value> {
    let parsed = match input? {
        Value::String(s) => serde_json::from_str::<Value>(s).ok()?,
        other => other.clone(),
    };
    if let Some(obj) = parsed.as_object()
        && let Some(inner) = obj.get("arguments")
    {
        return Some(inner.clone());
    }
    Some(parsed)
}

fn agents_call_member(action: &str, args: Option<&Obj>) -> String {
    let given = |k: &str| args.and_then(|a| a.get(k)).is_some_and(|v| !v.is_null());
    let str_eq = |k: &str, expected: &str| {
        args.and_then(|a| a.get(k)).and_then(Value::as_str) == Some(expected)
    };
    match action {
        "trigger_info" => if str_eq("action", "events") {
            "list_trigger_events"
        } else {
            "list_triggers"
        }
        .to_owned(),
        "trigger" => if str_eq("action", "create") {
            "create_trigger"
        } else {
            "manage_trigger"
        }
        .to_owned(),
        "manage_room" => if str_eq("action", "create") {
            "create_room"
        } else {
            "manage_room"
        }
        .to_owned(),
        "session_search" => if given("thread_id") || given("message_id") {
            "session_read"
        } else {
            "session_search"
        }
        .to_owned(),
        "show_widget" => if given("widget_id") {
            "update_widget"
        } else {
            "show_widget"
        }
        .to_owned(),
        "show_html" => if given("app_id") {
            "update_html"
        } else {
            "show_html"
        }
        .to_owned(),
        "x_search" => match args.and_then(|a| a.get("action")).and_then(Value::as_str) {
            Some("user_posts") => "x_user_posts",
            Some("post") => "x_post",
            Some("profile") => "x_profile",
            _ => "x_search",
        }
        .to_owned(),
        other => other.to_owned(),
    }
}

fn research_call_label(input: Option<&Value>) -> (&'static str, &'static str) {
    let own = call_arguments(input);
    let id = own
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|o| o.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let lower = id.to_lowercase();
    let words: Vec<&str> = lower
        .split(['.', '_', '@', '-'])
        .filter(|s| !s.is_empty())
        .skip(1)
        .collect();
    for word in words {
        if matches!(word, "x" | "twitter" | "tweet" | "tweets") {
            return ("Searched X", "activity.tool.searchedX");
        }
        if matches!(
            word,
            "people"
                | "person"
                | "persons"
                | "contact"
                | "contacts"
                | "email"
                | "emails"
                | "employee"
                | "employees"
                | "lead"
                | "leads"
                | "prospect"
                | "prospects"
        ) {
            return ("Looked up people", "activity.tool.lookedUpPeople");
        }
        if matches!(
            word,
            "company"
                | "companies"
                | "organization"
                | "organizations"
                | "organisation"
                | "organisations"
                | "org"
                | "orgs"
                | "firmographics"
                | "business"
                | "businesses"
        ) {
            return ("Looked up companies", "activity.tool.lookedUpCompanies");
        }
        if matches!(
            word,
            "funding"
                | "investor"
                | "investors"
                | "investment"
                | "investments"
                | "round"
                | "rounds"
        ) {
            return ("Looked up funding", "activity.tool.lookedUpFunding");
        }
        if word == "news" {
            return ("Read the news", "activity.tool.readNews");
        }
        if matches!(
            word,
            "linkedin"
                | "instagram"
                | "tiktok"
                | "youtube"
                | "reddit"
                | "facebook"
                | "threads"
                | "social"
        ) {
            return ("Looked up social data", "activity.tool.lookedUpSocial");
        }
        if matches!(word, "trend" | "trends") {
            return ("Looked up trends", "activity.tool.lookedUpTrends");
        }
        if matches!(word, "serp" | "google" | "bing" | "web") {
            return ("Searched the web", "activity.tool.searchedWeb");
        }
        if matches!(
            word,
            "seo"
                | "backlink"
                | "backlinks"
                | "keyword"
                | "keywords"
                | "domain"
                | "domains"
                | "ranking"
                | "rankings"
        ) {
            return ("Looked up SEO data", "activity.tool.lookedUpSeo");
        }
        if matches!(
            word,
            "image" | "images" | "video" | "voice" | "tts" | "speech" | "generate" | "generation"
        ) {
            return ("Generated media", "activity.tool.generatedMedia");
        }
    }
    ("Ran a research call", "activity.tool.ranResearchCall")
}

struct DescribedTool {
    app: Option<String>,
    label: String,
    label_key: Option<&'static str>,
    app_key: Option<&'static str>,
}

fn described_tool(name: &str, input: Option<&Value>) -> DescribedTool {
    if let Some((key, label)) = builtin_label(name) {
        return DescribedTool {
            app: None,
            label: label.to_owned(),
            label_key: Some(key),
            app_key: None,
        };
    }
    if let Some(after_mcp) = name.strip_prefix("mcp__") {
        let mut parts = after_mcp.split("__");
        let server = parts.next().unwrap_or("");
        let action = parts.collect::<Vec<_>>().join("__");
        if server == "composio" {
            let inner = described_tool(&action, None);
            return DescribedTool {
                app: inner.app,
                label: inner.label,
                label_key: None,
                app_key: None,
            };
        }
        if server == "computer" {
            return DescribedTool {
                app: Some("Computer".to_owned()),
                label: humanize(&action),
                label_key: computer_action_key(&action),
                app_key: app_key_for("Computer"),
            };
        }
        if server == "agents" {
            if action == "research_call" {
                let (label, label_key) = research_call_label(input);
                let app = if label == "Searched X" {
                    "X"
                } else {
                    "Research"
                };
                return DescribedTool {
                    app: Some(app.to_owned()),
                    label: label.to_owned(),
                    label_key: Some(label_key),
                    app_key: app_key_for(app),
                };
            }
            let args_val = call_arguments(input);
            let member = agents_call_member(&action, args_val.as_ref().and_then(Value::as_object));
            let research = match member.as_str() {
                "x_search" => Some(("X", None, "Searched X", "activity.tool.searchedX")),
                "x_user_posts" => Some(("X", None, "Read X posts", "activity.tool.readXPosts")),
                "x_post" => Some(("X", None, "Read an X post", "activity.tool.readXPost")),
                "x_profile" => Some((
                    "X",
                    None,
                    "Looked up an X profile",
                    "activity.tool.lookedUpXProfile",
                )),
                "research_search" => Some((
                    "Research",
                    Some("activity.app.research"),
                    "Searched research tools",
                    "activity.tool.searchedResearch",
                )),
                "research_endpoint" => Some((
                    "Research",
                    Some("activity.app.research"),
                    "Read a research tool",
                    "activity.tool.readResearchTool",
                )),
                _ => None,
            };
            if let Some((app, app_key, label, label_key)) = research {
                return DescribedTool {
                    app: Some(app.to_owned()),
                    label: label.to_owned(),
                    label_key: Some(label_key),
                    app_key,
                };
            }
            return DescribedTool {
                app: Some("Team".to_owned()),
                label: humanize(&member),
                label_key: team_action_key(&member),
                app_key: app_key_for("Team"),
            };
        }
        if server == "email" {
            return DescribedTool {
                app: Some("Email".to_owned()),
                label: humanize(action.strip_prefix("EMAIL_").unwrap_or(&action)),
                label_key: None,
                app_key: Some("activity.app.email"),
            };
        }
        if server == "device" {
            return DescribedTool {
                app: Some("Phone".to_owned()),
                label: humanize(action.strip_prefix("PHONE_").unwrap_or(&action)),
                label_key: None,
                app_key: None,
            };
        }
        if let Some(rest) = server.strip_prefix("claude_ai_") {
            return DescribedTool {
                app: Some(rest.replace('_', " ")),
                label: humanize(&action),
                label_key: None,
                app_key: None,
            };
        }
        return DescribedTool {
            app: Some(humanize(server)),
            label: humanize(&action),
            label_key: None,
            app_key: None,
        };
    }

    if let Some((slug, rest)) = name.split_once('_')
        && slug.len() >= 2
        && slug.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
        && slug
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return DescribedTool {
            app: Some(toolkit_name(slug)),
            label: humanize(rest),
            label_key: None,
            app_key: None,
        };
    }

    DescribedTool {
        app: None,
        label: humanize(name),
        label_key: None,
        app_key: None,
    }
}

pub fn bridged_call_name(title: &str, input: Option<&Value>, server_named: bool) -> String {
    let prefixes: &[&str] = if server_named {
        &["mcp__agents__", "agents__", "agents_"]
    } else {
        &["", "mcp__agents__", "agents__", "agents_"]
    };
    let Some(prefix) = prefixes
        .iter()
        .copied()
        .find(|p| title == format!("{p}use_tool"))
    else {
        return title.to_owned();
    };
    let inner_name: Option<String> = match input {
        Some(Value::Object(map)) => map.get("name").and_then(Value::as_str).map(str::to_owned),
        Some(Value::String(s)) => {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(s) {
                map.get("name").and_then(Value::as_str).map(str::to_owned)
            } else {
                s.lines().find_map(|line| {
                    let rest = line.strip_prefix("  \"name\": \"")?;
                    let end = rest
                        .strip_suffix("\",")
                        .or_else(|| rest.strip_suffix('"'))?;
                    (!end.contains('"') && !end.contains('\\')).then(|| end.to_owned())
                })
            }
        }
        _ => None,
    };
    if let Some(inner) = inner_name
        && !trim(&inner).is_empty()
        && CATALOG_TOOL_NAMES.binary_search(&inner.as_str()).is_ok()
    {
        return format!("{prefix}{inner}");
    }
    title.to_owned()
}

fn outcome_of_decision(decision: &str) -> &'static str {
    match decision {
        "auto-approved" | "user-approved" | "review-would-approve" => "allowed",
        "auto-denied" | "user-denied" | "user-undone" | "review-would-deny" => "denied",
        _ => "waiting",
    }
}

fn attach_description(row: &mut Obj, tool: &str, input: Option<&Value>) {
    let desc = described_tool(tool, input);
    row.insert(
        "app".to_owned(),
        desc.app.map(Value::String).unwrap_or(Value::Null),
    );
    row.insert("label".to_owned(), Value::String(desc.label));
    if let Some(lk) = desc.label_key {
        row.insert("labelKey".to_owned(), Value::String(lk.to_owned()));
    }
    if let Some(ak) = desc.app_key {
        row.insert("appKey".to_owned(), Value::String(ak.to_owned()));
    }
}

fn read_tool_runs(events_dir: &Path, thread_id: &str) -> Vec<Obj> {
    let (lines, _) = read_recent_lines(
        &events_dir.join(format!("{thread_id}.ndjson")),
        EVENTS_PER_THREAD,
        is_runtime_event,
    );
    let mut keys: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, Obj> = HashMap::new();
    for event in lines {
        let Some(obj) = event.as_object() else {
            continue;
        };
        let ev_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let item_type = obj.get("itemType").and_then(Value::as_str).unwrap_or("");
        if ev_type == "item.started" && item_type == "tool" {
            let turn_id = obj.get("turnId").and_then(Value::as_str).unwrap_or("");
            let item_or_event = obj
                .get("itemId")
                .and_then(Value::as_str)
                .or_else(|| obj.get("eventId").and_then(Value::as_str))
                .unwrap_or("");
            let key = stringify_raw(&json!([turn_id, item_or_event]));
            let title = obj
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let tool = bridged_call_name(title, obj.get("input"), true);
            let mut row = Obj::new();
            row.insert(
                "at".to_owned(),
                obj.get("createdAt")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            row.insert("threadId".to_owned(), Value::String(thread_id.to_owned()));
            if let Some(tid) = non_empty_str(obj, "turnId") {
                row.insert("turnId".to_owned(), Value::String(tid.to_owned()));
            }
            row.insert("tool".to_owned(), Value::String(tool.clone()));
            let summary_val = obj.get("step").and_then(Value::as_object).and_then(|step| {
                step.get("detail")
                    .filter(|v| !v.is_null())
                    .or_else(|| step.get("target").filter(|v| !v.is_null()))
                    .cloned()
            });
            if let Some(ref s) = summary_val {
                row.insert("summary".to_owned(), s.clone());
            }
            row.insert("outcome".to_owned(), Value::String("running".to_owned()));
            attach_description(&mut row, &tool, obj.get("input").or(summary_val.as_ref()));
            if !by_key.contains_key(&key) {
                keys.push(key.clone());
            }
            by_key.insert(key, row);
        } else if ev_type == "item.completed"
            && item_type == "tool"
            && let Some(item_id) = non_empty_str(obj, "itemId")
        {
            let turn_id = obj.get("turnId").and_then(Value::as_str).unwrap_or("");
            let key = stringify_raw(&json!([turn_id, item_id]));
            if let Some(run) = by_key.get_mut(&key) {
                let outcome = if obj.get("ok").and_then(Value::as_bool) == Some(true) {
                    "ran"
                } else {
                    "failed"
                };
                run.insert("outcome".to_owned(), Value::String(outcome.to_owned()));
            }
        }
    }
    keys.into_iter().filter_map(|k| by_key.remove(&k)).collect()
}

fn fold_decisions(rows: &[Value]) -> Vec<Obj> {
    let mut keys: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<&Obj>> = HashMap::new();
    for (idx, row) in rows.iter().enumerate() {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let key = obj
            .get("requestId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("row:{idx}"));
        if !groups.contains_key(&key) {
            keys.push(key.clone());
        }
        groups.entry(key).or_default().push(obj);
    }
    let mut folded = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(group) = groups.get(&key) else {
            continue;
        };
        let opened = group[0];
        let latest = group[group.len() - 1];
        let summary_row = group
            .iter()
            .copied()
            .find(|r| non_empty_str(r, "summary").is_some());
        let tool = latest
            .get("tool")
            .and_then(Value::as_str)
            .or_else(|| opened.get("tool").and_then(Value::as_str))
            .unwrap_or("unknown");
        let outcome = outcome_of_decision(
            latest
                .get("decision")
                .and_then(Value::as_str)
                .unwrap_or("card-shown"),
        );
        let mut row = Obj::new();
        row.insert(
            "at".to_owned(),
            opened
                .get("at")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        row.insert(
            "threadId".to_owned(),
            opened
                .get("threadId")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        if let Some(req_id) = opened.get("requestId").filter(|v| !v.is_null()) {
            row.insert("requestId".to_owned(), req_id.clone());
        }
        row.insert("tool".to_owned(), Value::String(tool.to_owned()));
        let mut summary_for_desc: Option<Value> = None;
        if let Some(sr) = summary_row {
            if let Some(s) = sr.get("summary") {
                row.insert("summary".to_owned(), s.clone());
                summary_for_desc = Some(s.clone());
            }
            if let Some(sc) = sr.get("summaryCode") {
                row.insert("summaryCode".to_owned(), sc.clone());
            }
            if let Some(sp) = sr.get("summaryParams") {
                row.insert("summaryParams".to_owned(), sp.clone());
            }
        }
        row.insert("outcome".to_owned(), Value::String(outcome.to_owned()));
        attach_description(&mut row, tool, summary_for_desc.as_ref());
        folded.push(row);
    }
    folded
}

/// `readBotActivity({ dataDir, eventsDir, botId, threadIds, limit })` (`server/activity.ts:321-359`).
pub fn read_bot_activity(
    data_dir: &Path,
    events_dir: &Path,
    bot_id: &str,
    thread_ids: &[String],
    limit: usize,
) -> Vec<Value> {
    let mut runs: Vec<Obj> = thread_ids
        .iter()
        .flat_map(|tid| read_tool_runs(events_dir, tid))
        .collect();
    let bot_decisions: Vec<Value> = read_decisions(data_dir, DECISION_SCAN)
        .into_iter()
        .filter(|row| row.get("botId").and_then(Value::as_str) == Some(bot_id))
        .collect();
    let decisions = fold_decisions(&bot_decisions);

    let mut matched_run: Vec<bool> = vec![false; runs.len()];
    let mut extra_rows: Vec<Obj> = Vec::new();
    for decision in decisions {
        if decision.get("outcome").and_then(Value::as_str) != Some("allowed") {
            extra_rows.push(decision);
            continue;
        }
        let asked_at = decision
            .get("at")
            .and_then(Value::as_str)
            .and_then(parse_iso_ms);
        let d_thread = decision
            .get("threadId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let d_tool = decision.get("tool").and_then(Value::as_str).unwrap_or("");
        let mut best_idx: Option<(usize, i64)> = None;
        if let Some(asked_ms) = asked_at {
            for (idx, run) in runs.iter().enumerate() {
                if matched_run[idx]
                    || run.get("threadId").and_then(Value::as_str).unwrap_or("") != d_thread
                    || run.get("tool").and_then(Value::as_str).unwrap_or("") != d_tool
                {
                    continue;
                }
                let Some(run_ms) = run.get("at").and_then(Value::as_str).and_then(parse_iso_ms)
                else {
                    continue;
                };
                let delta = run_ms - asked_ms;
                if !(-MATCH_BEFORE_MS..=MATCH_AFTER_MS).contains(&delta) {
                    continue;
                }
                let dist = delta.abs();
                if best_idx.is_none_or(|(_, prev)| dist < prev) {
                    best_idx = Some((idx, dist));
                }
            }
        }
        if let Some((idx, _)) = best_idx {
            matched_run[idx] = true;
            let best = &mut runs[idx];
            if let Some(summary) = non_empty_str(&decision, "summary") {
                best.insert("summary".to_owned(), Value::String(summary.to_owned()));
                if let Some(sc) = decision.get("summaryCode") {
                    best.insert("summaryCode".to_owned(), sc.clone());
                }
                if let Some(sp) = decision.get("summaryParams") {
                    best.insert("summaryParams".to_owned(), sp.clone());
                }
            }
            if let Some(req_id) = non_empty_str(&decision, "requestId") {
                best.insert("requestId".to_owned(), Value::String(req_id.to_owned()));
            }
        } else {
            extra_rows.push(decision);
        }
    }

    let mut rows: Vec<Value> = runs
        .into_iter()
        .chain(extra_rows)
        .map(Value::Object)
        .collect();
    rows.sort_by(|a, b| {
        let at_a = a.get("at").and_then(Value::as_str).unwrap_or("");
        let at_b = b.get("at").and_then(Value::as_str).unwrap_or("");
        at_b.cmp(at_a)
    });
    rows.truncate(limit.max(1));
    rows
}

// ============================================================================
// Plan Usage (`server/plan-usage.ts`, `server/instance-fleets.ts`, `server/config.ts`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanDriver {
    Claude,
    Codex,
    Grok,
    OpenCode,
    Antigravity,
}

impl PlanDriver {
    fn from_instance_driver(driver: &str) -> Option<Self> {
        match driver {
            "claudeAgent" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "grokAgent" => Some(Self::Grok),
            "opencodeGo" => Some(Self::OpenCode),
            "antigravityAgent" => Some(Self::Antigravity),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::OpenCode => "opencode",
            Self::Antigravity => "antigravity",
        }
    }

    fn product_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Grok => "Grok",
            Self::OpenCode => "OpenCode",
            Self::Antigravity => "Antigravity",
        }
    }
}

struct PlanAccount {
    id: String,
    name: String,
    driver: PlanDriver,
    environment: HashMap<String, String>,
    config_dir: Option<String>,
    no_usage: bool,
}

fn default_fleet_entries() -> Vec<(&'static str, &'static str, Option<&'static str>, bool)> {
    // (id, driver, displayName, isChatgptPlan)
    vec![
        ("grok", "grokAgent", None, false),
        ("claude", "claudeAgent", None, false),
        ("codex", "codex", None, false),
        ("chatgpt", "codex", Some("ChatGPT plan"), true),
        ("antigravity", "antigravityAgent", None, false),
        ("opencodeGo", "opencodeGo", None, false),
        ("claudeApi", "claudeAgent", Some("Claude (API key)"), false),
    ]
}

fn product_fleet_plan_additions() -> Vec<(&'static str, &'static str, Option<&'static str>, bool)> {
    vec![
        ("chatgpt", "codex", Some("ChatGPT plan"), true),
        ("claudeApi", "claudeAgent", Some("Claude (API key)"), false),
    ]
}

fn plan_accounts_from_config(cfg: &Obj) -> Vec<PlanAccount> {
    let configured = cfg
        .get("instances")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty());

    let mut entries: Vec<(String, Obj)> = Vec::new();
    if let Some(conf) = configured {
        let mut present: HashSet<String> = HashSet::new();
        for (id, val) in conf {
            let Some(obj) = val.as_object() else {
                continue;
            };
            if obj.get("driver").and_then(Value::as_str) == Some("computer") {
                continue;
            }
            present.insert(id.clone());
            entries.push((id.clone(), obj.clone()));
        }
        if conf.contains_key("claude") || conf.contains_key("grok") || conf.contains_key("codex") {
            for (id, driver, display_name, is_chatgpt_plan) in product_fleet_plan_additions() {
                if !present.contains(id) {
                    let mut obj = Obj::new();
                    obj.insert("driver".to_owned(), Value::String(driver.to_owned()));
                    if let Some(dn) = display_name {
                        obj.insert("displayName".to_owned(), Value::String(dn.to_owned()));
                    }
                    if is_chatgpt_plan {
                        obj.insert("config".to_owned(), json!({ "authMode": "chatgpt-plan" }));
                    }
                    entries.push((id.to_owned(), obj));
                }
            }
        }
    } else {
        for (id, driver, display_name, is_chatgpt_plan) in default_fleet_entries() {
            let mut obj = Obj::new();
            obj.insert("driver".to_owned(), Value::String(driver.to_owned()));
            if let Some(dn) = display_name {
                obj.insert("displayName".to_owned(), Value::String(dn.to_owned()));
            }
            if is_chatgpt_plan {
                obj.insert("config".to_owned(), json!({ "authMode": "chatgpt-plan" }));
            }
            entries.push((id.to_owned(), obj));
        }
    }

    let opencode_key = cfg
        .get("opencodeGo")
        .and_then(Value::as_object)
        .and_then(|o| o.get("apiKey"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut accounts = Vec::new();
    for (id, obj) in entries {
        let Some(driver_str) = obj.get("driver").and_then(Value::as_str) else {
            continue;
        };
        let Some(driver) = PlanDriver::from_instance_driver(driver_str) else {
            continue;
        };
        let display = obj
            .get("displayName")
            .and_then(Value::as_str)
            .map(trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| driver.product_name().to_owned());
        let cfg_obj = obj.get("config").and_then(Value::as_object);
        let config_dir = cfg_obj
            .and_then(|c| c.get("configDir"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let no_usage = cfg_obj
            .and_then(|c| c.get("authMode"))
            .and_then(Value::as_str)
            == Some("chatgpt-plan")
            || (driver == PlanDriver::Claude
                && cfg_obj
                    .and_then(|c| c.get("usageMeter"))
                    .and_then(Value::as_bool)
                    == Some(false));
        let mut environment: HashMap<String, String> = obj
            .get("environment")
            .and_then(Value::as_object)
            .map(|e| {
                e.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                    .collect()
            })
            .unwrap_or_default();
        if driver == PlanDriver::OpenCode
            && let Some(ref key) = opencode_key
        {
            environment
                .entry("OPENCODE_API_KEY".to_owned())
                .or_insert_with(|| key.clone());
        }
        accounts.push(PlanAccount {
            id,
            name: display,
            driver,
            environment,
            config_dir,
            no_usage,
        });
    }
    accounts
}

enum CredState {
    Missing,
    Expired,
    Valid,
}

fn secret_string(val: Option<&Value>) -> Option<&str> {
    let s = trim(val?.as_str()?);
    if s.is_empty() || s.len() > 16_000 || s.contains(['\r', '\n']) {
        return None;
    }
    Some(s)
}

fn time_ms_val(val: Option<&Value>) -> Option<i64> {
    match val? {
        Value::Number(n) => {
            let f = n.as_f64()?;
            if !f.is_finite() {
                return None;
            }
            Some((if f.abs() >= 1e12 { f } else { f * 1000.0 }) as i64)
        }
        Value::String(s) => {
            let t = trim(s);
            if t.is_empty() || t.len() > 80 {
                return None;
            }
            if t.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                && t.bytes().filter(|&b| b == b'.').count() <= 1
                && let Ok(f) = t.parse::<f64>()
                && f.is_finite()
            {
                return Some((if f.abs() >= 1e12 { f } else { f * 1000.0 }) as i64);
            }
            parse_iso_ms(t)
        }
        _ => None,
    }
}

fn read_small_json(path: &Path) -> Option<Value> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 1_000_000 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn resolve_claude_config_dir(
    config_dir: Option<&str>,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    let home = env
        .get("HOME")
        .or_else(|| env.get("USERPROFILE"))
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or("");
    if home.is_empty() {
        return None;
    }
    let configured = config_dir.map(trim).filter(|s| !s.is_empty()).or_else(|| {
        env.get("CLAUDE_CONFIG_DIR")
            .map(|s| trim(s))
            .filter(|s| !s.is_empty())
    });
    let expanded = match configured {
        Some("~") => PathBuf::from(home),
        Some(c) if c.starts_with("~/") => Path::new(home).join(&c[2..]),
        Some(c) => PathBuf::from(c),
        None => Path::new(home).join(".claude"),
    };
    if !expanded.is_absolute() {
        return None;
    }
    Some(expanded)
}

fn inspect_account_credential(
    account: &PlanAccount,
    env: &HashMap<String, String>,
    now_ms: i64,
) -> CredState {
    let mut merged = env.clone();
    for (k, v) in &account.environment {
        merged.insert(k.clone(), v.clone());
    }
    match account.driver {
        PlanDriver::Claude => {
            let Some(dir) = resolve_claude_config_dir(account.config_dir.as_deref(), &merged)
            else {
                return CredState::Missing;
            };
            let Some(root) = read_small_json(&dir.join(".credentials.json")) else {
                return CredState::Missing;
            };
            let Some(oauth) = root.get("claudeAiOauth").and_then(Value::as_object) else {
                return CredState::Missing;
            };
            if secret_string(oauth.get("accessToken")).is_none() {
                return CredState::Missing;
            }
            if let Some(exp) = time_ms_val(oauth.get("expiresAt"))
                && exp <= now_ms
            {
                return CredState::Expired;
            }
            CredState::Valid
        }
        PlanDriver::Codex => {
            let home = merged
                .get("CODEX_HOME")
                .map(|s| trim(s))
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    merged
                        .get("HOME")
                        .filter(|s| !s.is_empty())
                        .map(|h| Path::new(h).join(".codex"))
                });
            let Some(home) = home else {
                return CredState::Missing;
            };
            let Some(root) = read_small_json(&home.join("auth.json")) else {
                return CredState::Missing;
            };
            let Some(robj) = root.as_object() else {
                return CredState::Missing;
            };
            let tokens = robj.get("tokens").and_then(Value::as_object);
            let tok = tokens
                .and_then(|t| secret_string(t.get("access_token")))
                .or_else(|| secret_string(robj.get("access_token")));
            if tok.is_none() {
                return CredState::Missing;
            }
            let exp = tokens
                .and_then(|t| t.get("expires_at").or_else(|| t.get("expiresAt")))
                .or_else(|| robj.get("expires_at").or_else(|| robj.get("expiresAt")));
            if let Some(e) = time_ms_val(exp)
                && e <= now_ms
            {
                return CredState::Expired;
            }
            CredState::Valid
        }
        PlanDriver::Grok => {
            let home = merged
                .get("GROK_HOME")
                .map(|s| trim(s))
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    merged
                        .get("HOME")
                        .filter(|s| !s.is_empty())
                        .map(|h| Path::new(h).join(".grok"))
                });
            let Some(home) = home else {
                return CredState::Missing;
            };
            let Some(root) = read_small_json(&home.join("auth.json")) else {
                return CredState::Missing;
            };
            let Some(robj) = root.as_object() else {
                return CredState::Missing;
            };
            let check_rec = |rec: &Obj| -> Option<CredState> {
                secret_string(rec.get("access_token").or_else(|| rec.get("key")))?;
                if let Some(e) = time_ms_val(rec.get("expires_at").or_else(|| rec.get("expiresAt")))
                    && e <= now_ms
                {
                    return Some(CredState::Expired);
                }
                Some(CredState::Valid)
            };
            if let Some(st) = check_rec(robj) {
                return st;
            }
            let mut saw_expired = false;
            for v in robj.values() {
                if let Some(rec) = v.as_object()
                    && let Some(st) = check_rec(rec)
                {
                    match st {
                        CredState::Valid => return CredState::Valid,
                        CredState::Expired => saw_expired = true,
                        CredState::Missing => {}
                    }
                }
            }
            if saw_expired {
                CredState::Expired
            } else {
                CredState::Missing
            }
        }
        PlanDriver::OpenCode => {
            if merged
                .get("OPENCODE_API_KEY")
                .is_some_and(|k| !trim(k).is_empty() && !k.contains(['\r', '\n']))
            {
                return CredState::Valid;
            }
            let raw_val = merged
                .get("OPENCODE_AUTH_CONTENT")
                .map(|s| trim(s))
                .filter(|s| !s.is_empty())
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .or_else(|| {
                    let home = merged.get("HOME").filter(|s| !s.is_empty())?;
                    let xdg = merged
                        .get("XDG_DATA_HOME")
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| Path::new(home).join(".local/share"));
                    read_small_json(&xdg.join("opencode/auth.json")).or_else(|| {
                        read_small_json(
                            &Path::new(home).join("Library/Application Support/opencode/auth.json"),
                        )
                    })
                });
            let Some(stored) = raw_val.as_ref().and_then(Value::as_object) else {
                return CredState::Missing;
            };
            let entry = [stored.get("opencode-go"), stored.get("opencode")]
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .find(|rec| secret_string(rec.get("access").or_else(|| rec.get("key"))).is_some());
            let Some(rec) = entry else {
                return CredState::Missing;
            };
            if let Some(e) = time_ms_val(
                rec.get("expires")
                    .or_else(|| rec.get("expires_at"))
                    .or_else(|| rec.get("expiresAt")),
            ) && e <= now_ms
            {
                return CredState::Expired;
            }
            CredState::Valid
        }
        PlanDriver::Antigravity => CredState::Missing,
    }
}

fn closed_plan_window() -> Value {
    json!({
        "available": false,
        "remainingPercent": null,
        "usedPercent": null,
        "resetsAt": null
    })
}

fn plan_error_row(account: &PlanAccount, error: String) -> Value {
    let mut row = Obj::new();
    row.insert("id".to_owned(), Value::String(account.id.clone()));
    row.insert("name".to_owned(), Value::String(account.name.clone()));
    row.insert(
        "driver".to_owned(),
        Value::String(account.driver.as_str().to_owned()),
    );
    row.insert("plan".to_owned(), Value::Null);
    row.insert("ok".to_owned(), Value::Bool(false));
    row.insert("error".to_owned(), Value::String(error));
    row.insert("fiveHour".to_owned(), closed_plan_window());
    row.insert("weekly".to_owned(), closed_plan_window());
    row.insert("extra".to_owned(), Value::Array(Vec::new()));
    row.insert("models".to_owned(), Value::Array(Vec::new()));
    Value::Object(row)
}

/// Offline `GET /api/plan-usage` report (`server/plan-usage.ts`).
/// Returns `Err(reason)` (`501`) only if a live non-expired provider credential is present on disk
/// (requiring an outbound provider API call).
pub fn offline_plan_usage(
    cfg: &Obj,
    env: &HashMap<String, String>,
    now_ms: i64,
) -> Result<Value, String> {
    let accounts = plan_accounts_from_config(cfg);
    let mut providers = Vec::new();
    for account in accounts.into_iter().filter(|a| !a.no_usage) {
        if account.driver == PlanDriver::Antigravity {
            continue;
        }
        match inspect_account_credential(&account, env, now_ms) {
            CredState::Missing if account.driver == PlanDriver::OpenCode => {}
            CredState::Missing | CredState::Expired => {
                providers.push(plan_error_row(
                    &account,
                    format!("Sign in again in {}", account.driver.product_name()),
                ));
            }
            CredState::Valid => {
                return Err(format!(
                    "fetching live {} plan usage from provider API (outbound fetch not ported)",
                    account.driver.product_name()
                ));
            }
        }
    }
    let mut out = Obj::new();
    out.insert("fetchedAt".to_owned(), Value::String(iso(now_ms)));
    out.insert("providers".to_owned(), Value::Array(providers));
    Ok(Value::Object(out))
}

// ============================================================================
// Bot Footprint Diagnostics (`server/perf/bot-footprint.ts`, `server/bot-memory-cap.ts`)
// ============================================================================

/// `GET /api/diagnostics/bots` (`server/routes/perf-diagnostics.ts:24`).
pub fn bot_footprint_report(sample_at_ms: i64) -> Value {
    if cfg!(windows) {
        return json!({ "bots": null });
    }
    json!({
        "bots": {
            "at": sample_at_ms,
            "bots": 0,
            "shown": [],
            "shared": {
                "procs": 0,
                "threads": 0,
                "rssMB": 0,
                "cpuS": 0,
                "cpuPct": 0,
                "engines": 0,
                "browsers": 0
            },
            "cap": {
                "mb": null,
                "mode": null,
                "rung": "none",
                "offered": [],
                "stops": 0,
                "flagged": 0,
                "events": []
            }
        }
    })
}

// ============================================================================
// Provider Key Validation (`server/provider-key-check.ts`)
// ============================================================================

pub const PROVIDER_KEY_KINDS: &[&str] = &[
    "anthropic",
    "openai",
    "openrouter",
    "openaiCompat",
    "xai",
    "mistral",
    "cerebras",
    "groq",
    "greenference",
    "modelgo",
    "meta",
];

fn default_provider_url(kind: &str) -> &'static str {
    match kind {
        "anthropic" => "https://api.anthropic.com",
        "openai" => "https://api.openai.com/v1",
        "openrouter" | "openaiCompat" => "https://openrouter.ai/api/v1",
        "xai" => "https://api.x.ai/v1",
        "mistral" => "https://api.mistral.ai/v1",
        "cerebras" => "https://api.cerebras.ai/v1",
        "groq" => "https://api.groq.com/openai/v1",
        "greenference" => "https://llm.eu.greenference.com/v1",
        "modelgo" => "https://api.modelgo.ai/v1",
        "meta" => "https://api.meta.ai/v1",
        _ => "https://openrouter.ai/api/v1",
    }
}

pub fn provider_models_url(kind: &str, base: Option<&str>) -> String {
    let raw = base
        .map(trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_provider_url(kind));
    let root = raw.trim_end_matches('/');
    if kind == "anthropic" {
        if root.ends_with("/v1") {
            format!("{root}/models")
        } else {
            format!("{root}/v1/models")
        }
    } else {
        format!("{root}/models")
    }
}

fn is_loopback_hostname(hostname: &str) -> bool {
    let host = hostname
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(hostname);
    if host == "localhost" || host == "::1" {
        return true;
    }
    matches!(IpAddr::from_str(host), Ok(IpAddr::V4(v4)) if v4.octets()[0] == 127)
}

/// Checks whether `providerModelsUrl(kind, base)` is valid and allowed by `checkProviderKey`
/// (`https:` anywhere, or `http:` to loopback only).
pub fn provider_key_url_allowed(kind: &str, base: Option<&str>) -> bool {
    let Ok(parsed) = url::Url::parse(&provider_models_url(kind, base)) else {
        return false;
    };
    if parsed.scheme() == "https" {
        return true;
    }
    parsed.scheme() == "http" && parsed.host_str().is_some_and(is_loopback_hostname)
}

// ============================================================================
// Browser Engine Installability (`server/browser-engine.ts`)
// ============================================================================

/// Returns `Some(reason)` when `POST /api/browser-engine/install` must refuse with `409`
/// (`status.kind === "unavailable" && !status.installable`), or `None` when installable/ready.
pub fn browser_engine_uninstallable_reason(env: &HashMap<String, String>) -> Option<String> {
    let platform = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        std::env::consts::OS
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    if let Some(res_path) = env.get("OMB_RESOURCES_PATH").filter(|s| !s.is_empty()) {
        let dir = Path::new(res_path)
            .join("browser-engine")
            .join(format!("{platform}-{arch}"));
        if dir.exists() {
            let manifest = dir.join("manifest.json").exists();
            let engine = dir
                .join(if cfg!(windows) {
                    "agent-browser.exe"
                } else {
                    "agent-browser"
                })
                .exists();
            if !manifest || !engine {
                return Some(
                    "The desktop browser bundle is incomplete. Reinstall or update OpenMausBot to repair it."
                        .to_owned(),
                );
            }
            return None;
        }
    }
    let supported = matches!(
        (platform, arch),
        ("darwin", "arm64" | "x64") | ("linux", "arm64" | "x64") | ("win32", "x64")
    );
    if !supported {
        return Some(format!(
            "agent-browser publishes no build for {platform}-{arch}"
        ));
    }
    None
}

/// Parses a query parameter the way `Number(raw)` + `Number.isInteger(n) && n > 0` does in JS.
pub fn parse_positive_js_int(raw: &str) -> Option<usize> {
    let trimmed = trim(raw);
    if trimmed.is_empty() {
        return None;
    }
    let n = trimmed.parse::<f64>().ok()?;
    if !n.is_finite() || n.fract() != 0.0 || n <= 0.0 || n > (usize::MAX as f64) {
        return None;
    }
    Some(n as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_positive_int_matches_number_is_integer() {
        assert_eq!(parse_positive_js_int("1"), Some(1));
        assert_eq!(parse_positive_js_int(" 42 "), Some(42));
        assert_eq!(parse_positive_js_int("10.0"), Some(10));
        assert_eq!(parse_positive_js_int(""), None);
        assert_eq!(parse_positive_js_int("0"), None);
        assert_eq!(parse_positive_js_int("-5"), None);
        assert_eq!(parse_positive_js_int("1.5"), None);
        assert_eq!(parse_positive_js_int("abc"), None);
    }

    #[test]
    fn provider_key_url_checks_tls_and_loopback() {
        assert!(provider_key_url_allowed("openai", None));
        assert!(provider_key_url_allowed(
            "openaiCompat",
            Some("http://127.0.0.1:9999/v1")
        ));
        assert!(provider_key_url_allowed(
            "openaiCompat",
            Some("http://localhost:8080/v1")
        ));
        assert!(provider_key_url_allowed(
            "openaiCompat",
            Some("http://[::1]:8080/v1")
        ));
        assert!(!provider_key_url_allowed(
            "openaiCompat",
            Some("http://example.com/v1")
        ));
        assert!(!provider_key_url_allowed("openaiCompat", Some("not a url")));
    }

    #[test]
    fn described_tool_and_bridged_call_match_oracle() {
        let d = described_tool("Bash", None);
        assert_eq!(d.app, None);
        assert_eq!(d.label, "Ran a command");
        assert_eq!(d.label_key, Some("activity.tool.ranCommand"));

        let c = described_tool("GMAIL_SEND_EMAIL", None);
        assert_eq!(c.app.as_deref(), Some("Gmail"));
        assert_eq!(c.label, "Send email");

        let bridged = bridged_call_name(
            "mcp__agents__use_tool",
            Some(&json!({ "name": "list_bots", "arguments": {} })),
            true,
        );
        assert_eq!(bridged, "mcp__agents__list_bots");
        let t = described_tool(&bridged, None);
        assert_eq!(t.app.as_deref(), Some("Team"));
        assert_eq!(t.label, "List bots");
        assert_eq!(t.label_key, Some("activity.tool.team.listBots"));
        assert_eq!(t.app_key, Some("activity.app.team"));
    }

    #[test]
    fn announcements_returns_disabled_or_bundled_releases() {
        let dir = std::env::temp_dir().join(format!("orb-ann-test-{}", crate::js::new_id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            announcements_response(&dir, true, 1_800_000_000_000),
            json!({ "cards": [], "disabled": true })
        );
        let enabled = announcements_response(&dir, false, 1_800_000_000_000);
        assert_eq!(enabled["cards"], json!([]));
        assert_eq!(enabled["updatedAt"], json!("2026-11-11T00:00:00Z"));
        assert!(
            enabled["releases"]
                .as_array()
                .is_some_and(|r| !r.is_empty())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_runner_and_run_parsers_enforce_strict_patterns() {
        let runner = parse_runner(Some(
            "layout=installer\ndir=/opt/openmausbot\nheld=no\nrelease=yes\n",
        ))
        .expect("valid runner");
        assert_eq!(runner.layout, "installer");
        assert_eq!(runner.dir, "/opt/openmausbot");
        assert!(!runner.held);
        assert!(runner.release);
        assert!(parse_runner(Some("layout=bad\ndir=/opt/x\n")).is_none());

        let run = parse_run(Some(
            "run=3\nat=1700000000\nstate=done\nresult=updated\nversion=0.1.180\n",
        ))
        .expect("valid run");
        assert_eq!(run.run, 3);
        assert_eq!(run.at, 1_700_000_000_000);
        assert_eq!(run.result.as_deref(), Some("updated"));
        assert_eq!(run.version.as_deref(), Some("0.1.180"));
    }
}
