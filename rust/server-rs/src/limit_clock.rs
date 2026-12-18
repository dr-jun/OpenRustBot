//! The part of `LimitResetClock` (`server/limit-resets.ts`) that holds while no engine's plan usage
//! can be read and no engine is held (F44): when it last looked (`checkedAt`), and whether a
//! plan engine's sign-in is there to read usage with (`planAccountsFromInstances` and the
//! credential readers of `server/plan-usage.ts`).
//!
//! The sign-in check is wider than the original's: it says a sign-in may be there when any
//! credential file a plan engine reads exists, when a key a plan engine reads is set, or when the
//! keychain holds Claude Code's item, whatever engines are configured and whether or not the
//! file holds a token that is still good. The caller then answers that reading plan usage is not
//! ported, so it is never wrong, only sometimes not ported where the original would have found
//! nothing to read.
//!
//! Not ported: the reading of plan usage itself, holds, and the clock's own timer (`start`): this
//! port takes a new `checkedAt` when one is asked for and the last is older than the poll interval,
//! where the original's timer may have taken it a little before.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use serde_json::Value;

use crate::turn::App;

/// `CLAUDE_KEYCHAIN_SERVICE` (`server/plan-usage.ts:117`).
const CLAUDE_KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

fn clocks() -> &'static Mutex<HashMap<PathBuf, i64>> {
    static CLOCKS: OnceLock<Mutex<HashMap<PathBuf, i64>>> = OnceLock::new();
    CLOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `ensureFresh()` then `report().checkedAt` with no plan account to read: a look older than
/// `poll_ms` (or none yet) is taken again now.
pub fn checked_at(data_dir: &Path, now: i64, _refresh: bool, poll_ms: i64) -> i64 {
    let mut clocks = clocks().lock().unwrap_or_else(PoisonError::into_inner);
    let checked = clocks.entry(data_dir.to_path_buf()).or_insert(0);
    if now - *checked >= poll_ms {
        *checked = now;
    }
    *checked
}

/// `userHome(env)` on this platform.
fn home(env: &HashMap<String, String>) -> Option<PathBuf> {
    env.get("HOME")
        .or_else(|| env.get("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
}

fn set(env: &HashMap<String, String>, key: &str) -> bool {
    env.get(key).is_some_and(|value| !value.trim().is_empty())
}

/// A directory as `resolveClaudeConfigDir` expands it (`~` and `~/`), when absolute.
fn expand(dir: &str, home: Option<&Path>) -> Option<PathBuf> {
    let dir = dir.trim();
    let path = if dir == "~" {
        home?.to_path_buf()
    } else if let Some(rest) = dir.strip_prefix("~/") {
        home?.join(rest)
    } else {
        PathBuf::from(dir)
    };
    path.is_absolute().then_some(path)
}

/// Every place a plan engine reads a sign-in from, for one environment and Claude config folder.
fn credential_files(env: &HashMap<String, String>, config_dir: Option<&str>) -> Vec<PathBuf> {
    let home = home(env);
    let mut files = Vec::new();
    let claude_dir = config_dir
        .filter(|dir| !dir.trim().is_empty())
        .or_else(|| {
            env.get("CLAUDE_CONFIG_DIR")
                .map(String::as_str)
                .filter(|dir| !dir.trim().is_empty())
        })
        .map_or_else(
            || home.as_ref().map(|home| home.join(".claude")),
            |dir| expand(dir, home.as_deref()),
        );
    if let Some(dir) = claude_dir {
        files.push(dir.join(".credentials.json"));
    }
    match env.get("CODEX_HOME").filter(|dir| !dir.is_empty()) {
        Some(dir) => files.push(PathBuf::from(dir).join("auth.json")),
        None => files.extend(
            home.as_ref()
                .map(|home| home.join(".codex").join("auth.json")),
        ),
    }
    match env.get("GROK_HOME").filter(|dir| !dir.trim().is_empty()) {
        Some(dir) => files.push(PathBuf::from(dir.trim()).join("auth.json")),
        None => files.extend(
            home.as_ref()
                .map(|home| home.join(".grok").join("auth.json")),
        ),
    }
    if let Some(home) = &home {
        let data = env
            .get("XDG_DATA_HOME")
            .filter(|dir| !dir.is_empty())
            .map_or_else(|| home.join(".local").join("share"), PathBuf::from);
        files.push(data.join("opencode").join("auth.json"));
        files.push(
            home.join("Library")
                .join("Application Support")
                .join("opencode")
                .join("auth.json"),
        );
    }
    files
}

fn keychain_holds_claude() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", CLAUDE_KEYCHAIN_SERVICE])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether a plan engine's sign-in may be there to read usage with (see the module's words).
pub fn plan_sign_in_found(app: &App) -> bool {
    let env = app.app_config().env().clone();
    let mut places: Vec<(HashMap<String, String>, Option<String>)> = vec![(env.clone(), None)];
    for instance in app.engines.values() {
        let mut merged = env.clone();
        merged.extend(instance.env.clone());
        places.push((merged, None));
    }
    // `instances` of `config.json`: each one's own environment and Claude config folder.
    if let Ok(text) = std::fs::read_to_string(app.data_dir().join("config.json"))
        && let Ok(config) = serde_json::from_str::<Value>(&text)
        && let Some(instances) = config.get("instances").and_then(Value::as_object)
    {
        for entry in instances.values() {
            let mut merged = env.clone();
            if let Some(environment) = entry.get("environment").and_then(Value::as_object) {
                for (key, value) in environment {
                    if let Some(value) = value.as_str() {
                        merged.insert(key.clone(), value.to_owned());
                    }
                }
            }
            let config_dir = entry
                .get("config")
                .and_then(|config| config.get("configDir"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            places.push((merged, config_dir));
        }
    }
    for (env, config_dir) in &places {
        if set(env, "OPENCODE_API_KEY") || set(env, "OPENCODE_AUTH_CONTENT") {
            return true;
        }
        if credential_files(env, config_dir.as_deref())
            .iter()
            .any(|file| file.symlink_metadata().is_ok())
        {
            return true;
        }
    }
    // `sealedFixture()`: the original reads no keychain under `OMB_TEST_SEALED_PATH=1`.
    let sealed = env.get("OMB_TEST_SEALED_PATH").map(String::as_str) == Some("1");
    !sealed && keychain_holds_claude()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_look_is_taken_again_only_when_it_is_old() {
        let dir = PathBuf::from("/nonexistent/limit-clock-test");
        assert_eq!(checked_at(&dir, 1_000_000, false, 300_000), 1_000_000);
        assert_eq!(checked_at(&dir, 1_200_000, true, 300_000), 1_000_000);
        assert_eq!(checked_at(&dir, 1_300_000, false, 300_000), 1_300_000);
    }

    #[test]
    fn claude_folders_expand_as_the_driver_expands_them() {
        let home = PathBuf::from("/h");
        assert_eq!(expand("~", Some(&home)), Some(PathBuf::from("/h")));
        assert_eq!(expand("~/c", Some(&home)), Some(PathBuf::from("/h/c")));
        assert_eq!(expand("rel", Some(&home)), None);
        assert_eq!(expand("/abs", Some(&home)), Some(PathBuf::from("/abs")));
    }
}
