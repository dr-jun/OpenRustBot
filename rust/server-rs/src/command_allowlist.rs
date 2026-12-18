//! Per-bot exact command allowlist store (`server/command-allowlist.ts`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::js::{Obj, get_str, new_id, trim, utf16_len};
use crate::redact::redact_secrets_in_text;
use crate::store::write_atomic_mode;

const MAX_COMMAND_BYTES: usize = 16_384;
const MAX_CWD_BYTES: usize = 4_096;
const MAX_RULES_PER_BOT: usize = 200;
const MAX_STORE_BYTES: usize = 8 * 1024 * 1024;

/// `COMMAND_ALLOWLIST_DRIVERS` (`server/index.ts:1067-1070`).
pub const COMMAND_ALLOWLIST_DRIVERS: [&str; 12] = [
    "claudeAgent",
    "codex",
    "antigravityAgent",
    "grokAgent",
    "opencodeGo",
    "kimiAgent",
    "droidAgent",
    "cursorAgent",
    "qwenAgent",
    "geminiAgent",
    "hermesAgent",
    "customAcp",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandAllowlistCandidate {
    pub command: String,
    pub cwd: String,
    pub provider_instance_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCommandRule {
    pub id: String,
    pub bot_id: String,
    pub command: String,
    pub cwd: String,
    pub provider_instance_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowlistError {
    pub status: u16,
    pub message: String,
}

fn err(status: u16, message: impl Into<String>) -> AllowlistError {
    AllowlistError {
        status,
        message: message.into(),
    }
}

fn is_bot_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_rule_uuid_v4(id: &str) -> bool {
    let b = id.as_bytes();
    if b.len() != 36 {
        return false;
    }
    let hex_lo = |c: u8| matches!(c, b'0'..=b'9' | b'a'..=b'f');
    for (i, &c) in b.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => {
                if c != b'-' {
                    return false;
                }
            }
            14 => {
                if c != b'4' {
                    return false;
                }
            }
            19 => {
                if !matches!(c, b'8' | b'9' | b'a' | b'b') {
                    return false;
                }
            }
            _ => {
                if !hex_lo(c) {
                    return false;
                }
            }
        }
    }
    true
}

fn has_control_char(text: &str) -> bool {
    text.chars().any(char::is_control)
}

/// `validateCommandAllowlistCandidate` (`server/command-allowlist.ts:23-48`).
pub fn validate_candidate(value: &Value) -> Result<CommandAllowlistCandidate, AllowlistError> {
    let Some(map) = value.as_object() else {
        return Err(err(
            400,
            "A command, absolute working directory and engine instance are required.",
        ));
    };
    let Some(command) = get_str(map, "command") else {
        return Err(err(
            400,
            "The command must be nonempty text of at most 16384 bytes, without invalid control characters.",
        ));
    };
    let command_no_ws_ctl: String = command
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    if trim(command).is_empty()
        || command.len() > MAX_COMMAND_BYTES
        || has_control_char(&command_no_ws_ctl)
    {
        return Err(err(
            400,
            "The command must be nonempty text of at most 16384 bytes, without invalid control characters.",
        ));
    }
    if redact_secrets_in_text(command) != command {
        return Err(err(
            400,
            "Commands containing credentials cannot be saved. Use an environment variable instead.",
        ));
    }
    let Some(cwd) = get_str(map, "cwd") else {
        return Err(err(
            400,
            "The working directory must be an absolute path without parent-directory segments.",
        ));
    };
    if cwd.is_empty()
        || cwd.len() > MAX_CWD_BYTES
        || has_control_char(cwd)
        || !cwd.starts_with('/')
        || cwd.split('/').any(|seg| seg == "..")
    {
        return Err(err(
            400,
            "The working directory must be an absolute path without parent-directory segments.",
        ));
    }
    let Some(provider_instance_id) = get_str(map, "providerInstanceId") else {
        return Err(err(400, "A valid engine instance is required."));
    };
    if provider_instance_id.is_empty()
        || trim(provider_instance_id) != provider_instance_id
        || utf16_len(provider_instance_id) > 200
        || has_control_char(provider_instance_id)
    {
        return Err(err(400, "A valid engine instance is required."));
    }
    Ok(CommandAllowlistCandidate {
        command: command.to_owned(),
        cwd: cwd.to_owned(),
        provider_instance_id: provider_instance_id.to_owned(),
    })
}

pub fn command_allowlist_candidate(value: &Value) -> Option<CommandAllowlistCandidate> {
    validate_candidate(value).ok()
}

pub struct CommandAllowlistStore {
    filename: PathBuf,
    rules: Vec<StoredCommandRule>,
    unreadable: bool,
}

impl CommandAllowlistStore {
    pub fn open(data_dir: &Path) -> Self {
        let filename = data_dir.join("command-allowlist.json");
        let mut store = Self {
            filename,
            rules: Vec::new(),
            unreadable: false,
        };
        store.reload();
        store
    }

    pub fn reload(&mut self) {
        self.rules.clear();
        self.unreadable = false;
        let meta = match std::fs::symlink_metadata(&self.filename) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => {
                self.unreadable = true;
                return;
            }
        };
        if !meta.is_file() || meta.len() as usize > MAX_STORE_BYTES {
            self.unreadable = true;
            return;
        }
        let Ok(raw) = std::fs::read_to_string(&self.filename) else {
            self.unreadable = true;
            return;
        };
        let Ok(saved) = serde_json::from_str::<Value>(&raw) else {
            self.unreadable = true;
            return;
        };
        let Some(obj) = saved.as_object() else {
            self.unreadable = true;
            return;
        };
        if obj.get("version") != Some(&json!(1))
            || !obj.get("rules").is_some_and(Value::is_array)
            || obj.keys().any(|k| k != "version" && k != "rules")
        {
            self.unreadable = true;
            return;
        }
        let mut rules = Vec::new();
        let mut ids = HashSet::new();
        let mut counts: HashMap<String, usize> = HashMap::new();
        let Some(rows) = obj.get("rules").and_then(Value::as_array) else {
            self.unreadable = true;
            return;
        };
        for row in rows {
            let Some(row_obj) = row.as_object() else {
                self.unreadable = true;
                return;
            };
            if row_obj.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "id" | "botId" | "command" | "cwd" | "providerInstanceId"
                )
            }) {
                self.unreadable = true;
                return;
            }
            let (Some(id), Some(bot_id)) = (get_str(row_obj, "id"), get_str(row_obj, "botId"))
            else {
                self.unreadable = true;
                return;
            };
            if !is_rule_uuid_v4(id) || !ids.insert(id.to_owned()) || !is_bot_id(bot_id) {
                self.unreadable = true;
                return;
            }
            let Ok(candidate) = validate_candidate(row) else {
                self.unreadable = true;
                return;
            };
            let count = counts.entry(bot_id.to_owned()).or_insert(0);
            *count += 1;
            if *count > MAX_RULES_PER_BOT {
                self.unreadable = true;
                return;
            }
            rules.push(StoredCommandRule {
                id: id.to_owned(),
                bot_id: bot_id.to_owned(),
                command: candidate.command,
                cwd: candidate.cwd,
                provider_instance_id: candidate.provider_instance_id,
            });
        }
        self.rules = rules;
    }

    pub fn list(&self, bot_id: &str) -> Result<Vec<Value>, AllowlistError> {
        if !is_bot_id(bot_id) {
            return Err(err(400, "A valid bot id is required."));
        }
        Ok(self
            .rules
            .iter()
            .filter(|rule| rule.bot_id == bot_id)
            .map(|rule| {
                json!({
                    "command": rule.command,
                    "cwd": rule.cwd,
                    "providerInstanceId": rule.provider_instance_id,
                    "id": rule.id,
                })
            })
            .collect())
    }

    pub fn add(
        &mut self,
        bot_id: &str,
        candidate: CommandAllowlistCandidate,
    ) -> Result<StoredCommandRule, AllowlistError> {
        self.assert_writable()?;
        if !is_bot_id(bot_id) {
            return Err(err(400, "A valid bot id is required."));
        }
        let mut bot_count = 0usize;
        for rule in &self.rules {
            if rule.bot_id == bot_id {
                if rule.command == candidate.command
                    && rule.cwd == candidate.cwd
                    && rule.provider_instance_id == candidate.provider_instance_id
                {
                    return Ok(rule.clone());
                }
                bot_count += 1;
            }
        }
        if bot_count >= MAX_RULES_PER_BOT {
            return Err(err(400, "A bot may save at most 200 commands."));
        }
        let rule = StoredCommandRule {
            id: new_id(),
            bot_id: bot_id.to_owned(),
            command: candidate.command,
            cwd: candidate.cwd,
            provider_instance_id: candidate.provider_instance_id,
        };
        let mut next = self.rules.clone();
        next.push(rule.clone());
        self.save(next)?;
        Ok(rule)
    }

    pub fn remove(&mut self, bot_id: &str, rule_id: &str) -> Result<bool, AllowlistError> {
        self.assert_writable()?;
        if !is_bot_id(bot_id) {
            return Err(err(400, "A valid bot id is required."));
        }
        let next: Vec<StoredCommandRule> = self
            .rules
            .iter()
            .filter(|rule| rule.bot_id != bot_id || rule.id != rule_id)
            .cloned()
            .collect();
        if next.len() == self.rules.len() {
            return Ok(false);
        }
        self.save(next)?;
        Ok(true)
    }

    pub fn clear(&mut self, bot_id: &str) -> Result<(), AllowlistError> {
        self.assert_writable()?;
        if !is_bot_id(bot_id) {
            return Err(err(400, "A valid bot id is required."));
        }
        let next: Vec<StoredCommandRule> = self
            .rules
            .iter()
            .filter(|rule| rule.bot_id != bot_id)
            .cloned()
            .collect();
        if next.len() != self.rules.len() {
            self.save(next)?;
        }
        Ok(())
    }

    /// `CommandAllowlist.matches(botId, candidate)` (`server/command-allowlist.ts:134-138`).
    pub fn matches(&self, bot_id: &str, candidate: &CommandAllowlistCandidate) -> bool {
        if self.unreadable || !is_bot_id(bot_id) {
            return false;
        }
        self.rules.iter().any(|rule| {
            rule.bot_id == bot_id
                && rule.command == candidate.command
                && rule.cwd == candidate.cwd
                && rule.provider_instance_id == candidate.provider_instance_id
        })
    }

    fn assert_writable(&self) -> Result<(), AllowlistError> {
        if self.unreadable {
            Err(err(
                503,
                "Saved command rules could not be read. Repair the rule store before changing them.",
            ))
        } else {
            Ok(())
        }
    }

    fn save(&mut self, rules: Vec<StoredCommandRule>) -> Result<(), AllowlistError> {
        let rows: Vec<Value> = rules
            .iter()
            .map(|r| {
                let mut m = Obj::new();
                m.insert("command".into(), json!(r.command));
                m.insert("cwd".into(), json!(r.cwd));
                m.insert("providerInstanceId".into(), json!(r.provider_instance_id));
                m.insert("id".into(), json!(r.id));
                m.insert("botId".into(), json!(r.bot_id));
                Value::Object(m)
            })
            .collect();
        let serialized = serde_json::to_string_pretty(&json!({ "version": 1, "rules": rows }))
            .map_err(|e| err(500, format!("failed to serialize command allowlist: {e}")))?;
        if serialized.len() > MAX_STORE_BYTES {
            return Err(err(
                400,
                "The saved command rules exceed the storage limit.",
            ));
        }
        write_atomic_mode(&self.filename, &serialized, 0o600)
            .map_err(|e| err(500, format!("failed to save command allowlist: {e}")))?;
        self.rules = rules;
        Ok(())
    }
}
