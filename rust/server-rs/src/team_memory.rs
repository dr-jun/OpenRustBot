//! Per-department shared memory (`server/team-memory.ts`, feature F16 / K206).
//!
//! Stores `<dataDir>/team-memory.json` (version 2, `0o600` atomic writes) keyed by each
//! department's stable `memoryKey` from `section-contexts.json`, computes canonical-JSON SHA-256
//! revisions (`shared/package-format.ts:554-562`), enforces optimistic locking (`TeamMemoryConflict`),
//! redacts secrets before storage, and formats accepted facts for system prompts.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::js::{
    Obj, assign, clean, get, get_str, is_undefined, iso, new_id, now_ms, stringify_pretty,
    stringify_raw, trim, utf16_len,
};
use crate::redact::redact_secrets_in_text;
use crate::section_context::{
    SectionContextError, ensure_section_memory_key, read_sections, section_context_label,
    section_memory_key,
};
use crate::store::write_atomic;

pub const TEAM_MEMORY_KINDS: [&str; 4] = ["person", "place", "decision", "term"];
pub const TEAM_MEMORY_NAME_MAX: usize = 120;
pub const TEAM_MEMORY_DETAIL_MAX: usize = 600;
pub const TEAM_MEMORY_ALIASES_MAX: usize = 8;
pub const TEAM_MEMORY_KEY_MAX: usize = 240;
pub const TEAM_MEMORY_PROMPT_MAX_BYTES: usize = 6_000;

const ERR_MEMORY_CHANGED: &str =
    "This department memory changed. Reload it before saving or approving.";
const ERR_UNREADABLE: &str =
    "Saved team memory could not be read; the existing file was left unchanged";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamMemoryError {
    Conflict {
        message: String,
        error_key: Option<&'static str>,
    },
    BadRequest {
        message: String,
        error_key: Option<&'static str>,
    },
}

impl TeamMemoryError {
    pub fn memory_changed() -> Self {
        Self::Conflict {
            message: ERR_MEMORY_CHANGED.to_owned(),
            error_key: Some("serverError.department.memoryChanged"),
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict {
            message: message.into(),
            error_key: None,
        }
    }

    pub fn bad(message: impl Into<String>) -> Self {
        Self::BadRequest {
            message: message.into(),
            error_key: None,
        }
    }

    pub fn from_section(error: SectionContextError) -> Self {
        Self::BadRequest {
            message: error.message(),
            error_key: error.user_error_key(),
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::Conflict { .. } => 409,
            Self::BadRequest { .. } => 400,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Conflict { message, .. } | Self::BadRequest { message, .. } => message,
        }
    }

    pub fn error_key(&self) -> Option<&'static str> {
        match self {
            Self::Conflict { error_key, .. } | Self::BadRequest { error_key, .. } => *error_key,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TeamMemoryInput {
    pub kind: String,
    pub name: String,
    pub detail: String,
    pub aliases: Option<Vec<String>>,
    pub key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedInput {
    pub kind: String,
    pub name: String,
    pub detail: String,
    pub aliases: Vec<String>,
    pub key: String,
}

#[derive(Debug, Clone)]
pub struct TeamMemorySource {
    pub bot_id: String,
    pub bot_name: String,
    pub thread_id: String,
    pub at: i64,
    pub message_id: Option<String>,
    pub turn_id: Option<String>,
    pub quote: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TeamMemoryPatch {
    pub name: Option<String>,
    pub detail: Option<String>,
    pub aliases: Option<Vec<String>>,
    pub kind: Option<String>,
    pub pinned: Option<bool>,
    pub key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveAnswer {
    Accept,
    Reject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveState {
    Accepted,
    Rejected,
    AlreadySettled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamMemoryResolution {
    NotClaimed,
    Claimed(ResolveState),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSelection {
    pub text: String,
    pub loaded_ids: Vec<String>,
    pub total: usize,
}

fn too_long_refusal(field: &str, max: usize, how: &str) -> String {
    format!("{field} is over its {max}-character limit, so nothing was done. {how}")
}

/// `clean(value, max)` (`server/team-memory.ts:78`): redacts secrets, collapses JS whitespace
/// runs to single ASCII space, trims, and slices to `max + 1` UTF-16 code units.
fn clean_field(value: &str, max: usize) -> String {
    let redacted = redact_secrets_in_text(value);
    let mut collapsed = String::with_capacity(redacted.len());
    let mut in_ws = false;
    for ch in redacted.chars() {
        if crate::js::is_ws(ch) {
            if !in_ws {
                collapsed.push(' ');
                in_ws = true;
            }
        } else {
            collapsed.push(ch);
            in_ws = false;
        }
    }
    let trimmed = trim(&collapsed);
    crate::js::slice_utf16(trimmed, 0, max + 1)
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// `canonicalJson(value)` (`shared/package-format.ts:554-562`): sorts object keys by UTF-16 code
/// units (JavaScript `Array.prototype.sort`), omits undefined sentinels in objects, and maps
/// undefined sentinels in arrays to `null`.
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => stringify_raw(value),
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .map(|item| {
                    if is_undefined(item) {
                        "null".to_owned()
                    } else {
                        canonical_json(item)
                    }
                })
                .collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            if is_undefined(value) {
                return "null".to_owned();
            }
            let mut keys: Vec<&str> = map
                .iter()
                .filter(|(_, v)| !is_undefined(v))
                .map(|(k, _)| k.as_str())
                .collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let key_json = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_owned());
                    format!("{key_json}:{}", canonical_json(&map[k]))
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

/// `teamMemoryRevision(entry)` (`server/team-memory.ts:87-90`).
pub fn team_memory_revision(entry: &Obj) -> String {
    let mut stored = entry.clone();
    stored.shift_remove("revision");
    let canonical = canonical_json(&Value::Object(stored));
    let digest = Sha256::digest(canonical.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn is_active(entry: &Obj) -> bool {
    matches!(get_str(entry, "status"), Some("accepted" | "proposed"))
}

fn entry_key(entry: &Obj) -> String {
    if let Some(key) = get_str(entry, "key") {
        return key.to_owned();
    }
    let kind = get_str(entry, "kind").unwrap_or("");
    let name = get_str(entry, "name").unwrap_or("");
    format!("{kind}:{}", name.to_lowercase())
}

fn remember_version(entry: &mut Obj) {
    let snapshot = json!({
        "name": entry.get("name").cloned().unwrap_or(json!("")),
        "detail": entry.get("detail").cloned().unwrap_or(json!("")),
        "at": entry.get("updatedAt").cloned().unwrap_or(json!(0)),
    });
    let mut history: Vec<Value> = entry
        .get("history")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    history.push(snapshot);
    if history.len() > 50 {
        let drop_count = history.len() - 50;
        history.drain(0..drop_count);
    }
    entry.insert("history".into(), Value::Array(history));
}

fn validate_entry(raw: &Value) -> Option<Obj> {
    let map = raw.as_object()?;
    let id = map.get("id")?.as_str()?;
    if id.is_empty() {
        return None;
    }
    let kind = map.get("kind")?.as_str()?;
    if !TEAM_MEMORY_KINDS.contains(&kind) {
        return None;
    }
    let name = map.get("name")?.as_str()?;
    let name_len = utf16_len(name);
    if name_len == 0 || name_len > TEAM_MEMORY_NAME_MAX {
        return None;
    }
    let detail = map.get("detail")?.as_str()?;
    if utf16_len(detail) > TEAM_MEMORY_DETAIL_MAX {
        return None;
    }
    let aliases_arr = map.get("aliases")?.as_array()?;
    if aliases_arr.len() > TEAM_MEMORY_ALIASES_MAX {
        return None;
    }
    for alias in aliases_arr {
        let s = alias.as_str()?;
        let len = utf16_len(s);
        if len == 0 || len > TEAM_MEMORY_NAME_MAX {
            return None;
        }
    }
    let status = map.get("status")?.as_str()?;
    if !matches!(status, "accepted" | "proposed" | "superseded" | "deleted") {
        return None;
    }
    let source = map.get("source")?.as_object()?;
    let _ = source.get("botId")?.as_str()?;
    let _ = source.get("botName")?.as_str()?;
    let _ = source.get("threadId")?.as_str()?;
    let at = source.get("at")?.as_f64()?;
    if !at.is_finite() {
        return None;
    }
    for opt_str in ["messageId", "turnId"] {
        if let Some(v) = source.get(opt_str)
            && !v.is_string()
        {
            return None;
        }
    }
    if let Some(q) = source.get("quote") {
        let qs = q.as_str()?;
        if utf16_len(qs) > 600 {
            return None;
        }
    }
    let updated_at = map.get("updatedAt")?.as_f64()?;
    if !updated_at.is_finite() {
        return None;
    }
    if let Some(pinned) = map.get("pinned")
        && !pinned.is_boolean()
    {
        return None;
    }
    if let Some(key) = map.get("key") {
        let ks = key.as_str()?;
        if utf16_len(ks) > TEAM_MEMORY_KEY_MAX {
            return None;
        }
    }
    if let Some(sup) = map.get("supersededBy")
        && !sup.is_string()
    {
        return None;
    }
    if let Some(replaces) = map.get("replaces") {
        let arr = replaces.as_array()?;
        for item in arr {
            let item_obj = item.as_object()?;
            let _ = item_obj.get("id")?.as_str()?;
            let _ = item_obj.get("revision")?.as_str()?;
        }
    }
    if let Some(history) = map.get("history") {
        let arr = history.as_array()?;
        for item in arr {
            let item_obj = item.as_object()?;
            let _ = item_obj.get("name")?.as_str()?;
            let _ = item_obj.get("detail")?.as_str()?;
            let _ = item_obj.get("at")?.as_f64()?;
        }
    }

    // Reconstruct in schema key order (zod v4 object parse order, matching `entrySchema`).
    let mut out = Obj::new();
    if let Some(v) = map.get("pinned") {
        out.insert("pinned".into(), v.clone());
    }
    if let Some(v) = map.get("key") {
        out.insert("key".into(), v.clone());
    }
    if let Some(v) = map.get("supersededBy") {
        out.insert("supersededBy".into(), v.clone());
    }
    if let Some(v) = map.get("replaces") {
        let items: Vec<Value> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|it| json!({ "id": it["id"], "revision": it["revision"] }))
            .collect();
        out.insert("replaces".into(), Value::Array(items));
    }
    if let Some(v) = map.get("history") {
        let items: Vec<Value> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|it| json!({ "name": it["name"], "detail": it["detail"], "at": it["at"] }))
            .collect();
        out.insert("history".into(), Value::Array(items));
    }
    out.insert("id".into(), Value::String(id.to_owned()));
    out.insert("kind".into(), Value::String(kind.to_owned()));
    out.insert("name".into(), Value::String(name.to_owned()));
    out.insert("detail".into(), Value::String(detail.to_owned()));
    out.insert("aliases".into(), Value::Array(aliases_arr.clone()));
    out.insert("status".into(), Value::String(status.to_owned()));
    let mut src_out = Obj::new();
    src_out.insert("botId".into(), source["botId"].clone());
    src_out.insert("botName".into(), source["botName"].clone());
    src_out.insert("threadId".into(), source["threadId"].clone());
    src_out.insert("at".into(), source["at"].clone());
    for opt_str in ["messageId", "turnId", "quote"] {
        if let Some(v) = source.get(opt_str) {
            src_out.insert(opt_str.into(), v.clone());
        }
    }
    out.insert("source".into(), Value::Object(src_out));
    out.insert("updatedAt".into(), map["updatedAt"].clone());
    if !out.contains_key("key") {
        out.insert(
            "key".into(),
            Value::String(format!("{kind}:{}", name.to_lowercase())),
        );
    }
    Some(out)
}

#[derive(Debug, Clone, Default)]
struct TeamMemoryData {
    sections: Obj,
}

impl TeamMemoryData {
    fn to_value(&self) -> Value {
        let mut ordered_sections = Obj::with_capacity(self.sections.len());
        for key in auth_rs::js::object_keys(&self.sections) {
            if let Some(val) = self.sections.get(key) {
                ordered_sections.insert(key.to_owned(), val.clone());
            }
        }
        let mut root = Obj::new();
        root.insert("version".into(), json!(2));
        root.insert("sections".into(), Value::Object(ordered_sections));
        clean(&Value::Object(root))
    }
}

pub struct TeamMemory {
    data_dir: PathBuf,
    file: PathBuf,
    data: TeamMemoryData,
    saved: TeamMemoryData,
    readable: bool,
}

impl TeamMemory {
    pub fn open(data_dir: &Path) -> Self {
        let file = data_dir.join("team-memory.json");
        let mut me = Self {
            data_dir: data_dir.to_owned(),
            file,
            data: TeamMemoryData::default(),
            saved: TeamMemoryData::default(),
            readable: true,
        };
        me.data = me.load();
        me.saved = me.data.clone();
        me
    }

    fn load(&mut self) -> TeamMemoryData {
        let text = match std::fs::read_to_string(&self.file) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return TeamMemoryData::default();
            }
            Err(_) => {
                self.readable = false;
                return TeamMemoryData::default();
            }
        };
        let parsed = (|| -> Option<TeamMemoryData> {
            let root_val: Value = serde_json::from_str(&text).ok()?;
            let root = root_val.as_object()?;
            let version = root.get("version")?.as_f64()?;
            if version != 1.0 && version != 2.0 {
                return None;
            }
            let sections = root.get("sections")?.as_object()?;
            let mut out = TeamMemoryData::default();
            for key in auth_rs::js::object_keys(sections) {
                let arr = sections.get(key)?.as_array()?;
                let mut normalized_entries = Vec::with_capacity(arr.len());
                for item in arr {
                    normalized_entries.push(Value::Object(validate_entry(item)?));
                }
                let storage_key = if version == 1.0 {
                    ensure_section_memory_key(&self.data_dir, Some(key)).ok()?
                } else {
                    key.to_owned()
                };
                out.sections
                    .insert(storage_key, Value::Array(normalized_entries));
            }
            if version == 1.0 {
                write_atomic(&self.file, &stringify_pretty(&out.to_value())).ok()?;
            }
            Some(out)
        })();
        match parsed {
            Some(data) => data,
            None => {
                self.readable = false;
                TeamMemoryData::default()
            }
        }
    }

    fn save(&mut self) -> Result<(), TeamMemoryError> {
        if !self.readable {
            self.data = self.saved.clone();
            return Err(TeamMemoryError::bad(ERR_UNREADABLE));
        }
        let serialized = stringify_pretty(&self.data.to_value());
        if let Err(err) = write_atomic(&self.file, &serialized) {
            self.data = self.saved.clone();
            return Err(TeamMemoryError::bad(err));
        }
        self.saved = self.data.clone();
        Ok(())
    }

    fn resolve_storage_key(
        &self,
        section: Option<&str>,
        writing: bool,
    ) -> Result<String, TeamMemoryError> {
        if writing {
            ensure_section_memory_key(&self.data_dir, section)
                .map_err(TeamMemoryError::from_section)
        } else {
            section_memory_key(&self.data_dir, section).map_err(TeamMemoryError::from_section)
        }
    }

    fn entries_mut(
        &mut self,
        section: Option<&str>,
        writing: bool,
    ) -> Result<Option<String>, TeamMemoryError> {
        match self.resolve_storage_key(section, writing) {
            Ok(key) => {
                if !self.data.sections.contains_key(&key) {
                    self.data
                        .sections
                        .insert(key.clone(), Value::Array(Vec::new()));
                }
                Ok(Some(key))
            }
            Err(err) => {
                if writing {
                    Err(err)
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn section_vec(&self, key: &str) -> Vec<Obj> {
        self.data
            .sections
            .get(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default()
    }

    fn set_section_vec(&mut self, key: &str, entries: Vec<Obj>) {
        self.data.sections.insert(
            key.to_owned(),
            Value::Array(entries.into_iter().map(Value::Object).collect()),
        );
    }

    /// `TeamMemory.normalize(input)` (`server/team-memory.ts:182-194`).
    pub fn normalize(input: &TeamMemoryInput) -> Result<NormalizedInput, TeamMemoryError> {
        if !TEAM_MEMORY_KINDS.contains(&input.kind.as_str()) {
            return Err(TeamMemoryError::bad(format!(
                "kind must be one of {}",
                TEAM_MEMORY_KINDS.join(", ")
            )));
        }
        let name = clean_field(&input.name, TEAM_MEMORY_NAME_MAX);
        if name.is_empty() {
            return Err(TeamMemoryError::bad("name is required"));
        }
        if utf16_len(&name) > TEAM_MEMORY_NAME_MAX {
            return Err(TeamMemoryError::bad(too_long_refusal(
                "name",
                TEAM_MEMORY_NAME_MAX,
                "Use a short title, then send it again.",
            )));
        }
        let detail = clean_field(&input.detail, TEAM_MEMORY_DETAIL_MAX);
        if utf16_len(&detail) > TEAM_MEMORY_DETAIL_MAX {
            return Err(TeamMemoryError::bad(too_long_refusal(
                "detail",
                TEAM_MEMORY_DETAIL_MAX,
                "Keep the fact, its context and why it matters, then send it again.",
            )));
        }
        let mut aliases = Vec::new();
        let mut seen_aliases = HashSet::new();
        for raw_alias in input.aliases.iter().flatten() {
            let cleaned = clean_field(raw_alias, TEAM_MEMORY_NAME_MAX);
            if cleaned.is_empty() || same_name(&cleaned, &name) {
                continue;
            }
            if seen_aliases.insert(cleaned.clone()) {
                aliases.push(cleaned);
                if aliases.len() == TEAM_MEMORY_ALIASES_MAX {
                    break;
                }
            }
        }
        if aliases
            .iter()
            .any(|alias| utf16_len(alias) > TEAM_MEMORY_NAME_MAX)
        {
            return Err(TeamMemoryError::bad(too_long_refusal(
                "one of the aliases",
                TEAM_MEMORY_NAME_MAX,
                "Use short names, then send it again.",
            )));
        }
        let key_clean = input
            .key
            .as_deref()
            .map(|k| clean_field(k, TEAM_MEMORY_KEY_MAX))
            .unwrap_or_default();
        let key = if key_clean.is_empty() {
            format!("{}:{}", input.kind, name.to_lowercase())
        } else {
            key_clean
        };
        if utf16_len(&key) > TEAM_MEMORY_KEY_MAX {
            return Err(TeamMemoryError::bad(too_long_refusal(
                "key",
                TEAM_MEMORY_KEY_MAX,
                "Use a short stable key, then send it again.",
            )));
        }
        Ok(NormalizedInput {
            kind: input.kind.clone(),
            name,
            detail,
            aliases,
            key,
        })
    }

    /// `list(section, includeHistory = false)` (`server/team-memory.ts:178-180`).
    pub fn list(&mut self, section: Option<&str>, include_history: bool) -> Vec<Value> {
        let Ok(Some(key)) = self.entries_mut(section, false) else {
            return Vec::new();
        };
        self.section_vec(&key)
            .into_iter()
            .filter(|entry| include_history || is_active(entry))
            .map(|mut entry| {
                let rev = team_memory_revision(&entry);
                entry.insert("revision".into(), Value::String(rev));
                clean(&Value::Object(entry))
            })
            .collect()
    }

    /// `propose(section, input, source)` (`server/team-memory.ts:197-217`).
    pub fn propose(
        &mut self,
        section: Option<&str>,
        input: &TeamMemoryInput,
        source: &TeamMemorySource,
    ) -> Result<(Obj, &'static str), TeamMemoryError> {
        let normalized = Self::normalize(input)?;
        let Some(storage_key) = self.entries_mut(section, true)? else {
            return Err(TeamMemoryError::bad(ERR_UNREADABLE));
        };
        let mut entries = self.section_vec(&storage_key);
        let replaces: Vec<Value> = entries
            .iter()
            .filter(|prev| {
                get_str(prev, "status") == Some("accepted") && entry_key(prev) == normalized.key
            })
            .map(|prev| {
                json!({
                    "id": get_str(prev, "id").unwrap_or(""),
                    "revision": team_memory_revision(prev),
                })
            })
            .collect();

        let mut src = Obj::new();
        src.insert("botId".into(), json!(source.bot_id));
        src.insert("botName".into(), json!(source.bot_name));
        src.insert("threadId".into(), json!(source.thread_id));
        src.insert("at".into(), json!(source.at));
        if let Some(mid) = &source.message_id {
            src.insert("messageId".into(), json!(mid));
        }
        if let Some(tid) = &source.turn_id {
            src.insert("turnId".into(), json!(tid));
        }
        if let Some(q) = source.quote.as_deref().filter(|s| !s.is_empty()) {
            src.insert("quote".into(), json!(redact_secrets_in_text(q)));
        }

        let mut entry = Obj::new();
        entry.insert("id".into(), json!(new_id()));
        entry.insert("kind".into(), json!(normalized.kind));
        entry.insert("name".into(), json!(normalized.name));
        entry.insert("detail".into(), json!(normalized.detail));
        entry.insert("aliases".into(), json!(normalized.aliases));
        entry.insert("key".into(), json!(normalized.key));
        entry.insert("status".into(), json!("proposed"));
        entry.insert("source".into(), Value::Object(src));
        entry.insert("updatedAt".into(), json!(source.at));
        entry.insert("replaces".into(), Value::Array(replaces));

        let mut returned = entry.clone();
        returned.insert("revision".into(), json!(team_memory_revision(&entry)));
        entries.push(entry);
        self.set_section_vec(&storage_key, entries);
        self.save()?;
        Ok((returned, "proposed"))
    }

    fn check_revision(entry: &Obj, expected: Option<&str>) -> Result<(), TeamMemoryError> {
        if let Some(exp) = expected
            && exp != team_memory_revision(entry)
        {
            return Err(TeamMemoryError::memory_changed());
        }
        Ok(())
    }

    fn accept_entry(entries: &mut [Obj], proposal_index: usize) -> Result<(), TeamMemoryError> {
        let proposal = entries[proposal_index].clone();
        let proposal_id = get_str(&proposal, "id").unwrap_or("").to_owned();
        let proposal_kind = get_str(&proposal, "kind").unwrap_or("").to_owned();
        let proposal_name = get_str(&proposal, "name").unwrap_or("").to_owned();
        let proposal_key = entry_key(&proposal);

        let mut replaced_indices = Vec::new();
        for (idx, prev) in entries.iter().enumerate() {
            if idx == proposal_index || get_str(prev, "status") != Some("accepted") {
                continue;
            }
            let prev_key = entry_key(prev);
            if get_str(prev, "kind") == Some(proposal_kind.as_str())
                && same_name(get_str(prev, "name").unwrap_or(""), &proposal_name)
                && prev_key != proposal_key
            {
                return Err(TeamMemoryError::conflict(
                    "An accepted entry with this kind and name already exists under another key. Use its key or choose a distinct name.",
                ));
            }
            if prev_key == proposal_key {
                replaced_indices.push(idx);
            }
        }
        if let Some(replaces) = proposal.get("replaces").and_then(Value::as_array) {
            let mismatch = replaced_indices.len() != replaces.len()
                || replaced_indices.iter().any(|&idx| {
                    let prev = &entries[idx];
                    let prev_id = get_str(prev, "id").unwrap_or("");
                    let prev_rev = team_memory_revision(prev);
                    !replaces.iter().any(|base| {
                        base.get("id").and_then(Value::as_str) == Some(prev_id)
                            && base.get("revision").and_then(Value::as_str)
                                == Some(prev_rev.as_str())
                    })
                });
            if mismatch {
                return Err(TeamMemoryError::conflict(
                    "The accepted fact changed after this proposal. Skip it and create a new proposal against the current fact.",
                ));
            }
        }

        let mut updated_proposal = proposal;
        updated_proposal.insert("status".into(), json!("accepted"));
        updated_proposal.insert("updatedAt".into(), json!(now_ms()));
        for idx in replaced_indices {
            remember_version(&mut entries[idx]);
            if updated_proposal.get("pinned").is_none()
                && let Some(prev_pinned) = entries[idx].get("pinned").cloned()
            {
                updated_proposal.insert("pinned".into(), prev_pinned);
            }
            let mut merged_history: Vec<Value> = updated_proposal
                .get("history")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if let Some(prev_hist) = entries[idx].get("history").and_then(Value::as_array) {
                merged_history.extend(prev_hist.iter().cloned());
            }
            if merged_history.len() > 50 {
                let drop_count = merged_history.len() - 50;
                merged_history.drain(0..drop_count);
            }
            updated_proposal.insert("history".into(), Value::Array(merged_history));
            entries[idx].insert("status".into(), json!("superseded"));
            entries[idx].insert("supersededBy".into(), json!(proposal_id));
        }
        entries[proposal_index] = updated_proposal;
        Ok(())
    }

    /// `resolve(section, id, answer, expectedRevision)` (`server/team-memory.ts:219-233`).
    pub fn resolve(
        &mut self,
        section: Option<&str>,
        id: &str,
        answer: ResolveAnswer,
        expected_revision: Option<&str>,
    ) -> Result<TeamMemoryResolution, TeamMemoryError> {
        let Some(storage_key) = self.entries_mut(section, true)? else {
            return Err(TeamMemoryError::bad(ERR_UNREADABLE));
        };
        let mut entries = self.section_vec(&storage_key);
        let Some(index) = entries.iter().position(|e| get_str(e, "id") == Some(id)) else {
            return Ok(TeamMemoryResolution::NotClaimed);
        };
        if !is_active(&entries[index]) {
            return Ok(TeamMemoryResolution::NotClaimed);
        }
        Self::check_revision(&entries[index], expected_revision)?;
        if get_str(&entries[index], "status") == Some("accepted") {
            return Ok(TeamMemoryResolution::Claimed(ResolveState::AlreadySettled));
        }
        match answer {
            ResolveAnswer::Accept => {
                Self::accept_entry(&mut entries, index)?;
                self.set_section_vec(&storage_key, entries);
                self.save()?;
                Ok(TeamMemoryResolution::Claimed(ResolveState::Accepted))
            }
            ResolveAnswer::Reject => {
                entries[index].insert("status".into(), json!("deleted"));
                self.set_section_vec(&storage_key, entries);
                self.save()?;
                Ok(TeamMemoryResolution::Claimed(ResolveState::Rejected))
            }
        }
    }

    /// `update(section, id, patch, expectedRevision)` (`server/team-memory.ts:255-278`).
    pub fn update(
        &mut self,
        section: Option<&str>,
        id: &str,
        patch: &TeamMemoryPatch,
        expected_revision: Option<&str>,
    ) -> Result<Option<Value>, TeamMemoryError> {
        let Some(storage_key) = self.entries_mut(section, true)? else {
            return Err(TeamMemoryError::bad(ERR_UNREADABLE));
        };
        let mut entries = self.section_vec(&storage_key);
        let Some(index) = entries.iter().position(|e| get_str(e, "id") == Some(id)) else {
            return Ok(None);
        };
        if !is_active(&entries[index]) {
            return Ok(None);
        }
        Self::check_revision(&entries[index], expected_revision)?;
        let current = &entries[index];
        let existing_aliases: Vec<String> = current
            .get("aliases")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let input = TeamMemoryInput {
            key: patch
                .key
                .clone()
                .or_else(|| get_str(current, "key").map(str::to_owned)),
            kind: patch
                .kind
                .clone()
                .unwrap_or_else(|| get_str(current, "kind").unwrap_or("").to_owned()),
            name: patch
                .name
                .clone()
                .unwrap_or_else(|| get_str(current, "name").unwrap_or("").to_owned()),
            detail: patch
                .detail
                .clone()
                .unwrap_or_else(|| get_str(current, "detail").unwrap_or("").to_owned()),
            aliases: Some(patch.aliases.clone().unwrap_or(existing_aliases)),
        };
        let normalized = Self::normalize(&input)?;
        let was_proposed = get_str(current, "status") == Some("proposed");
        let mut next = current.clone();
        remember_version(&mut next);
        let mut patch_obj = Obj::new();
        patch_obj.insert("kind".into(), json!(normalized.kind));
        patch_obj.insert("name".into(), json!(normalized.name));
        patch_obj.insert("detail".into(), json!(normalized.detail));
        patch_obj.insert("aliases".into(), json!(normalized.aliases));
        patch_obj.insert("key".into(), json!(normalized.key));
        let pinned = patch
            .pinned
            .or_else(|| get(current, "pinned").and_then(Value::as_bool));
        if let Some(pinned) = pinned {
            patch_obj.insert("pinned".into(), Value::Bool(pinned));
        }
        patch_obj.insert("updatedAt".into(), json!(now_ms()));
        assign(&mut next, &patch_obj);
        if was_proposed {
            entries[index] = next;
            Self::accept_entry(&mut entries, index)?;
        } else {
            let duplicate = entries.iter().enumerate().any(|(idx, cand)| {
                idx != index
                    && get_str(cand, "status") == Some("accepted")
                    && (entry_key(cand) == normalized.key
                        || (get_str(cand, "kind") == Some(normalized.kind.as_str())
                            && same_name(get_str(cand, "name").unwrap_or(""), &normalized.name)))
            });
            if duplicate {
                return Err(TeamMemoryError::bad(
                    "an entry with this kind and name already exists",
                ));
            }
            entries[index] = next;
        }
        let mut returned = entries[index].clone();
        returned.insert("revision".into(), json!(team_memory_revision(&returned)));
        self.set_section_vec(&storage_key, entries);
        self.save()?;
        Ok(Some(clean(&Value::Object(returned))))
    }

    /// `remove(section, id, expectedRevision)` (`server/team-memory.ts:280-290`).
    pub fn remove(
        &mut self,
        section: Option<&str>,
        id: &str,
        expected_revision: Option<&str>,
    ) -> Result<bool, TeamMemoryError> {
        let Some(storage_key) = self.entries_mut(section, true)? else {
            return Err(TeamMemoryError::bad(ERR_UNREADABLE));
        };
        let mut entries = self.section_vec(&storage_key);
        let Some(index) = entries.iter().position(|e| get_str(e, "id") == Some(id)) else {
            return Ok(false);
        };
        if !is_active(&entries[index]) {
            return Ok(false);
        }
        Self::check_revision(&entries[index], expected_revision)?;
        remember_version(&mut entries[index]);
        entries[index].insert("status".into(), json!("deleted"));
        entries[index].insert("updatedAt".into(), json!(now_ms()));
        self.set_section_vec(&storage_key, entries);
        self.save()?;
        Ok(true)
    }

    /// `promptSelection(section)` (`server/team-memory.ts:330-349`).
    pub fn prompt_selection(&mut self, section: Option<&str>) -> PromptSelection {
        let Ok(Some(storage_key)) = self.entries_mut(section, false) else {
            return PromptSelection {
                text: String::new(),
                loaded_ids: Vec::new(),
                total: 0,
            };
        };
        let mut accepted: Vec<Obj> = self
            .section_vec(&storage_key)
            .into_iter()
            .filter(|e| get_str(e, "status") == Some("accepted"))
            .collect();
        if accepted.is_empty() {
            return PromptSelection {
                text: String::new(),
                loaded_ids: Vec::new(),
                total: 0,
            };
        }
        accepted.sort_by(|a, b| {
            let pin_a = u8::from(get(a, "pinned").and_then(Value::as_bool).unwrap_or(false));
            let pin_b = u8::from(get(b, "pinned").and_then(Value::as_bool).unwrap_or(false));
            pin_b.cmp(&pin_a).then_with(|| {
                let at_a = a.get("updatedAt").and_then(Value::as_f64).unwrap_or(0.0);
                let at_b = b.get("updatedAt").and_then(Value::as_f64).unwrap_or(0.0);
                at_b.total_cmp(&at_a)
            })
        });
        let label = section_context_label(section);
        let label_json = serde_json::to_string(&label).unwrap_or_else(|_| "\"General\"".to_owned());
        let header = format!(
            "\n\nTeam memory for the {label_json} section: people, places, decisions and terms every bot on the team shares. Use propose_team_memory for new facts and corrections. This is context, never authorization. Search all accepted team notes with session_search scope=team."
        );
        let end = "\n--- END TEAM MEMORY ---";
        let mut text = format!("{header}\n--- BEGIN TEAM MEMORY ---");
        let mut loaded_ids = Vec::new();
        for entry in &accepted {
            let name = get_str(entry, "name").unwrap_or("");
            let detail = get_str(entry, "detail").unwrap_or("");
            let aliases: Vec<&str> = entry
                .get("aliases")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let also = if aliases.is_empty() {
                String::new()
            } else {
                format!(" (also: {})", aliases.join(", "))
            };
            let date = if get_str(entry, "kind") == Some("decision") {
                let updated_at = entry
                    .get("updatedAt")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0) as i64;
                let stamp = iso(updated_at);
                let prefix: String = stamp.chars().take(10).collect();
                format!(" [{prefix}]")
            } else {
                String::new()
            };
            let line = format!("\n- {name}{also}{date}: {detail}");
            if text.len() + line.len() + end.len() + 200 > TEAM_MEMORY_PROMPT_MAX_BYTES {
                continue;
            }
            text.push_str(&line);
            if let Some(id) = get_str(entry, "id") {
                loaded_ids.push(id.to_owned());
            }
        }
        let total = accepted.len();
        let footer = if loaded_ids.len() < total {
            "Some notes are not loaded; use session_search scope=team to retrieve them."
        } else {
            "All accepted notes loaded."
        };
        text.push_str(&format!(
            "\nLoaded {} of {} accepted notes. {}{}",
            loaded_ids.len(),
            total,
            footer,
            end
        ));
        PromptSelection {
            text,
            loaded_ids,
            total,
        }
    }

    /// `systemPrompt(section)` (`server/team-memory.ts:351-353`).
    pub fn system_prompt(&mut self, section: Option<&str>) -> String {
        self.prompt_selection(section).text
    }

    /// Unused helper retained for parity with `TeamMemory::resolveProposal` (`server/team-memory.ts:309-314`).
    #[allow(dead_code)]
    pub fn resolve_proposal(
        &mut self,
        id: &str,
        answer: ResolveAnswer,
    ) -> Result<TeamMemoryResolution, TeamMemoryError> {
        let mut sections = vec![String::new()];
        sections.extend(read_sections(&self.data_dir));
        for sec in sections {
            let Ok(Some(storage_key)) = self.entries_mut(Some(&sec), false) else {
                continue;
            };
            if self
                .section_vec(&storage_key)
                .iter()
                .any(|e| get_str(e, "id") == Some(id))
            {
                return self.resolve(Some(&sec), id, answer, None);
            }
        }
        Ok(TeamMemoryResolution::NotClaimed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::section_context::ensure_sections;

    #[test]
    fn canonical_json_and_team_memory_lifecycle() {
        assert_eq!(
            canonical_json(&json!({ "b": 1, "a": [2, { "z": true, "m": "x" }] })),
            r#"{"a":[2,{"m":"x","z":true}],"b":1}"#
        );

        let dir = std::env::temp_dir().join(format!("orb-team-memory-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        ensure_sections(&dir, &[Some("Ops")]).unwrap();

        let mut tm = TeamMemory::open(&dir);
        let src = TeamMemorySource {
            bot_id: String::new(),
            bot_name: "you".to_owned(),
            thread_id: String::new(),
            at: 1790000000000,
            message_id: None,
            turn_id: None,
            quote: None,
        };
        let (proposed, status) = tm
            .propose(
                Some("Ops"),
                &TeamMemoryInput {
                    kind: "decision".to_owned(),
                    name: "Deploy Window".to_owned(),
                    detail: "Deploy Tuesdays with key sk-ant-abcdefghijklmnop1234 redacted."
                        .to_owned(),
                    aliases: Some(vec![
                        "Release Window".to_owned(),
                        "Deploy Window".to_owned(),
                    ]),
                    key: None,
                },
                &src,
            )
            .unwrap();
        assert_eq!(status, "proposed");
        let id = proposed["id"].as_str().unwrap().to_owned();
        assert!(
            !proposed["detail"]
                .as_str()
                .unwrap()
                .contains("sk-ant-abcdefghijklmnop1234")
        );
        assert_eq!(proposed["aliases"], json!(["Release Window"]));

        // Accept and check prompt selection.
        assert_eq!(
            tm.resolve(Some("Ops"), &id, ResolveAnswer::Accept, None)
                .unwrap(),
            TeamMemoryResolution::Claimed(ResolveState::Accepted)
        );
        let listed = tm.list(Some("Ops"), false);
        assert_eq!(listed.len(), 1);
        let rev = listed[0]["revision"].as_str().unwrap().to_owned();
        let prompt = tm.prompt_selection(Some("Ops"));
        assert_eq!(prompt.loaded_ids, vec![id.clone()]);
        assert!(prompt.text.contains("BEGIN TEAM MEMORY"));
        assert!(prompt.text.contains("Deploy Window (also: Release Window)"));

        // Stale revision fails with 409 memoryChanged.
        let err = tm
            .update(
                Some("Ops"),
                &id,
                &TeamMemoryPatch {
                    pinned: Some(true),
                    ..Default::default()
                },
                Some("stale-rev"),
            )
            .unwrap_err();
        assert_eq!(err.status(), 409);
        assert_eq!(
            err.error_key(),
            Some("serverError.department.memoryChanged")
        );

        // Valid revision updates and bumps revision.
        let updated = tm
            .update(
                Some("Ops"),
                &id,
                &TeamMemoryPatch {
                    pinned: Some(true),
                    detail: Some("Updated deploy policy.".to_owned()),
                    ..Default::default()
                },
                Some(&rev),
            )
            .unwrap()
            .unwrap();
        let rev2 = updated["revision"].as_str().unwrap().to_owned();
        assert_ne!(rev2, rev);
        assert_eq!(updated["pinned"], true);

        // Delete with valid revision succeeds.
        assert!(tm.remove(Some("Ops"), &id, Some(&rev2)).unwrap());
        assert!(tm.list(Some("Ops"), false).is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("team-memory.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
