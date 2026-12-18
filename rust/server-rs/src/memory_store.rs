//! Per-bot memory document store (`server/memory-store.ts`): safe path allowlist, symlink/escape
//! protection, capacity metrics matching `load_memory`, atomic `0600` writes with `expectedHash`
//! conflict detection, and index/topic/log overview.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{Value, json};

use crate::js::{Obj, obj};
use crate::memory_journal::hash_memory_text;
use crate::memory_upkeep::text::locale_compare;
use crate::redact::redact_secrets_in_text;
use crate::store::write_atomic;
use crate::workspace::{
    MEMORY_MAX_BYTES, MEMORY_MAX_LINES, ensure_workspace, is_memory_topic_name, workspace_dir,
};

pub const MEMORY_INDEX: &str = "MEMORY.md";
pub const MEMORY_FILE_MAX_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryDocKind {
    Index,
    Topic,
    Log,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDocRef {
    pub path: String,
    pub kind: MemoryDocKind,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryStoreErrorCode {
    Path,
    Conflict,
    TooLarge,
    Forbidden,
}

impl MemoryStoreErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Conflict => "conflict",
            Self::TooLarge => "too-large",
            Self::Forbidden => "forbidden",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryStoreError {
    pub status: u16,
    pub code: MemoryStoreErrorCode,
    pub message: String,
    pub current_hash: Option<String>,
    pub current: Option<String>,
}

impl MemoryStoreError {
    fn new(code: MemoryStoreErrorCode, status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            current_hash: None,
            current: None,
        }
    }

    fn conflict(message: impl Into<String>, current_hash: String, current: String) -> Self {
        Self {
            status: 409,
            code: MemoryStoreErrorCode::Conflict,
            message: message.into(),
            current_hash: Some(current_hash),
            current: Some(current),
        }
    }
}

fn is_valid_bot_id(bot_id: &str) -> bool {
    !bot_id.is_empty()
        && bot_id.len() <= 128
        && bot_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn path_error(path: &str) -> MemoryStoreError {
    let quoted = serde_json::to_string(path).unwrap_or_else(|_| format!("\"{path}\""));
    MemoryStoreError::new(
        MemoryStoreErrorCode::Path,
        400,
        format!(
            "not a memory file: {quoted} — use MEMORY.md, memory/<topic>.md or memory/log/<day>.md"
        ),
    )
}

/// Allowlist of three shapes (`server/memory-store.ts:53-64`): `MEMORY.md`, `memory/<topic>.md`,
/// `memory/log/<day>.md`.
pub fn parse_memory_path(path: &str) -> Result<MemoryDocRef, MemoryStoreError> {
    if path.is_empty() {
        return Err(path_error(path));
    }
    if path == MEMORY_INDEX {
        return Ok(MemoryDocRef {
            path: path.to_owned(),
            kind: MemoryDocKind::Index,
            name: MEMORY_INDEX.to_owned(),
        });
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() == 2 && parts[0] == "memory" && is_memory_topic_name(parts[1]) {
        return Ok(MemoryDocRef {
            path: path.to_owned(),
            kind: MemoryDocKind::Topic,
            name: parts[1].to_owned(),
        });
    }
    if parts.len() == 3
        && parts[0] == "memory"
        && parts[1] == "log"
        && is_memory_topic_name(parts[2])
    {
        return Ok(MemoryDocRef {
            path: path.to_owned(),
            kind: MemoryDocKind::Log,
            name: parts[2].to_owned(),
        });
    }
    Err(path_error(path))
}

fn assert_bot_id(bot_id: &str) -> Result<(), MemoryStoreError> {
    if !is_valid_bot_id(bot_id) {
        return Err(MemoryStoreError::new(
            MemoryStoreErrorCode::Path,
            400,
            "invalid bot id",
        ));
    }
    Ok(())
}

fn relative_path(doc: &MemoryDocRef) -> PathBuf {
    match doc.kind {
        MemoryDocKind::Index => PathBuf::from(MEMORY_INDEX),
        MemoryDocKind::Topic => PathBuf::from("memory").join(&doc.name),
        MemoryDocKind::Log => PathBuf::from("memory").join("log").join(&doc.name),
    }
}

/// `resolveMemoryPath` (`server/memory-store.ts:77-102`): ensures ancestors stay inside the real
/// workspace root and rejects symlinked target files.
pub fn resolve_memory_path(
    data_dir: &Path,
    bot_id: &str,
    path: &str,
) -> Result<PathBuf, MemoryStoreError> {
    assert_bot_id(bot_id)?;
    let doc = parse_memory_path(path)?;
    let root = workspace_dir(data_dir, bot_id);
    let absolute = root.join(relative_path(&doc));
    let Ok(real_root) = std::fs::canonicalize(&root) else {
        return Ok(absolute);
    };
    let mut ancestor = absolute
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.clone());
    while !ancestor.exists() && ancestor != root {
        match ancestor.parent() {
            Some(parent) => ancestor = parent.to_path_buf(),
            None => break,
        }
    }
    let real_ancestor = std::fs::canonicalize(&ancestor).map_err(|_| {
        let quoted = serde_json::to_string(path).unwrap_or_else(|_| format!("\"{path}\""));
        MemoryStoreError::new(
            MemoryStoreErrorCode::Path,
            400,
            format!("memory path escapes the workspace: {quoted}"),
        )
    })?;
    if real_ancestor != real_root && !real_ancestor.starts_with(&real_root) {
        let quoted = serde_json::to_string(path).unwrap_or_else(|_| format!("\"{path}\""));
        return Err(MemoryStoreError::new(
            MemoryStoreErrorCode::Path,
            400,
            format!("memory path escapes the workspace: {quoted}"),
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(&absolute)
        && meta.file_type().is_symlink()
    {
        let quoted = serde_json::to_string(path).unwrap_or_else(|_| format!("\"{path}\""));
        return Err(MemoryStoreError::new(
            MemoryStoreErrorCode::Path,
            400,
            format!("memory file is a link, not a file: {quoted}"),
        ));
    }
    Ok(absolute)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryCapacity {
    pub lines: usize,
    pub bytes: usize,
    pub max_lines: usize,
    pub max_bytes: usize,
    pub loaded_lines: usize,
    pub loaded_bytes: usize,
    pub truncated: bool,
    pub hash: String,
}

impl MemoryCapacity {
    pub fn to_value(&self) -> Value {
        let mut map = Obj::new();
        map.insert("lines".into(), json!(self.lines));
        map.insert("bytes".into(), json!(self.bytes));
        map.insert("maxLines".into(), json!(self.max_lines));
        map.insert("maxBytes".into(), json!(self.max_bytes));
        map.insert("loadedLines".into(), json!(self.loaded_lines));
        map.insert("loadedBytes".into(), json!(self.loaded_bytes));
        map.insert("truncated".into(), Value::Bool(self.truncated));
        map.insert("hash".into(), json!(self.hash));
        Value::Object(map)
    }
}

/// `memoryCapacity` (`server/memory-store.ts:135-157`).
pub fn memory_capacity(raw: &str) -> MemoryCapacity {
    let lines = if raw.is_empty() {
        0
    } else {
        raw.split('\n').count()
    };
    let mut loaded = raw.to_owned();
    let mut truncated = false;
    if lines > MEMORY_MAX_LINES {
        loaded = raw
            .split('\n')
            .take(MEMORY_MAX_LINES)
            .collect::<Vec<_>>()
            .join("\n");
        truncated = true;
    }
    if loaded.len() > MEMORY_MAX_BYTES {
        let mut end = MEMORY_MAX_BYTES;
        while end > 0 && !loaded.is_char_boundary(end) {
            end -= 1;
        }
        loaded = loaded[..end].trim_end_matches('\u{FFFD}').to_owned();
        truncated = true;
    }
    let loaded_lines = if loaded.is_empty() {
        0
    } else {
        loaded.split('\n').count()
    };
    MemoryCapacity {
        lines,
        bytes: raw.len(),
        max_lines: MEMORY_MAX_LINES,
        max_bytes: MEMORY_MAX_BYTES,
        loaded_lines,
        loaded_bytes: loaded.len(),
        truncated,
        hash: hash_memory_text(raw),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryFileInfo {
    pub path: String,
    pub name: String,
    pub bytes: u64,
    pub modified_at: i64,
}

impl MemoryFileInfo {
    pub fn to_value(&self) -> Value {
        let mut map = Obj::new();
        map.insert("path".into(), json!(self.path));
        map.insert("name".into(), json!(self.name));
        map.insert("bytes".into(), json!(self.bytes));
        map.insert("modifiedAt".into(), json!(self.modified_at));
        Value::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryOverview {
    pub bot_id: String,
    pub workspace_path: String,
    pub index: MemoryCapacity,
    pub topics: Vec<MemoryFileInfo>,
    pub logs: Vec<MemoryFileInfo>,
}

impl MemoryOverview {
    pub fn to_obj(&self) -> Obj {
        let mut map = Obj::new();
        map.insert("botId".into(), json!(self.bot_id));
        map.insert("workspacePath".into(), json!(self.workspace_path));
        map.insert("index".into(), self.index.to_value());
        map.insert(
            "topics".into(),
            Value::Array(self.topics.iter().map(MemoryFileInfo::to_value).collect()),
        );
        map.insert(
            "logs".into(),
            Value::Array(self.logs.iter().map(MemoryFileInfo::to_value).collect()),
        );
        map
    }

    pub fn to_value(&self) -> Value {
        Value::Object(self.to_obj())
    }
}

fn list_markdown(dir: &Path, prefix: &str) -> Vec<MemoryFileInfo> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_memory_topic_name(&name) {
            continue;
        }
        // lstat, not stat: a symlinked topic is not a memory file.
        let Ok(info) = std::fs::symlink_metadata(dir.join(&name)) else {
            continue;
        };
        if !info.file_type().is_file() {
            continue;
        }
        let modified_at = info
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| (d.as_secs_f64() * 1000.0).round() as i64)
            .unwrap_or(0);
        files.push(MemoryFileInfo {
            path: format!("{prefix}/{name}"),
            name,
            bytes: info.len(),
            modified_at,
        });
    }
    files.sort_by(|a, b| {
        b.modified_at
            .cmp(&a.modified_at)
            .then_with(|| locale_compare(&a.name, &b.name))
    });
    files
}

fn read_utf8_lossy(path: &Path) -> std::io::Result<String> {
    Ok(String::from_utf8_lossy(&std::fs::read(path)?).into_owned())
}

/// `memoryOverview` (`server/memory-store.ts:180-197`).
pub fn memory_overview(data_dir: &Path, bot_id: &str) -> Result<MemoryOverview, MemoryStoreError> {
    assert_bot_id(bot_id)?;
    let root = workspace_dir(data_dir, bot_id);
    let index_path = resolve_memory_path(data_dir, bot_id, MEMORY_INDEX)?;
    let raw = read_utf8_lossy(&index_path).unwrap_or_default();
    Ok(MemoryOverview {
        bot_id: bot_id.to_owned(),
        workspace_path: root.to_string_lossy().into_owned(),
        index: memory_capacity(&raw),
        topics: list_markdown(&root.join("memory"), "memory"),
        logs: list_markdown(&root.join("memory").join("log"), "memory/log"),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDoc {
    pub path: String,
    pub text: String,
    pub hash: String,
    pub exists: bool,
}

impl MemoryDoc {
    pub fn to_obj(&self) -> Obj {
        obj(json!({
            "path": self.path,
            "text": self.text,
            "hash": self.hash,
            "exists": self.exists,
        }))
    }

    pub fn to_value(&self) -> Value {
        Value::Object(self.to_obj())
    }
}

/// `readMemoryDoc` (`server/memory-store.ts:206-215`).
pub fn read_memory_doc(
    data_dir: &Path,
    bot_id: &str,
    path: &str,
) -> Result<MemoryDoc, MemoryStoreError> {
    let absolute = resolve_memory_path(data_dir, bot_id, path)?;
    match read_utf8_lossy(&absolute) {
        Ok(text) => {
            let hash = hash_memory_text(&text);
            Ok(MemoryDoc {
                path: path.to_owned(),
                text,
                hash,
                exists: true,
            })
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(MemoryDoc {
            path: path.to_owned(),
            text: String::new(),
            hash: hash_memory_text(""),
            exists: false,
        }),
        Err(err) => Err(MemoryStoreError::new(
            MemoryStoreErrorCode::Path,
            500,
            err.to_string(),
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryWriteResult {
    pub path: String,
    pub before: Option<String>,
    pub after: String,
    pub hash: String,
}

fn ensure_private_dir_all(path: &Path) -> Result<(), MemoryStoreError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|err| MemoryStoreError::new(MemoryStoreErrorCode::Path, 500, err.to_string()))
}

/// `writeMemoryDoc` (`server/memory-store.ts:225-255`): atomic `0600` write, secret redaction,
/// `413` size cap, and optional `expectedHash` `409` conflict refusal.
pub fn write_memory_doc(
    data_dir: &Path,
    bot_id: &str,
    path: &str,
    text: &str,
    expected_hash: Option<&str>,
) -> Result<MemoryWriteResult, MemoryStoreError> {
    let doc = parse_memory_path(path)?;
    assert_bot_id(bot_id)?;
    ensure_workspace(data_dir, bot_id, None)
        .map_err(|err| MemoryStoreError::new(MemoryStoreErrorCode::Path, 500, err))?;
    if doc.kind == MemoryDocKind::Log {
        ensure_private_dir_all(&workspace_dir(data_dir, bot_id).join("memory").join("log"))?;
    }
    let absolute = resolve_memory_path(data_dir, bot_id, path)?;
    let after = redact_secrets_in_text(text);
    if after.len() > MEMORY_FILE_MAX_BYTES {
        return Err(MemoryStoreError::new(
            MemoryStoreErrorCode::TooLarge,
            413,
            format!(
                "memory files are capped at {}KB — move longer notes into memory/<topic>.md files",
                MEMORY_FILE_MAX_BYTES / 1024
            ),
        ));
    }
    let current = read_memory_doc(data_dir, bot_id, path)?;
    if let Some(expected) = expected_hash
        && expected != current.hash
    {
        return Err(MemoryStoreError::conflict(
            "this file changed since you opened it — reload to see the new version, or save again to overwrite it",
            current.hash,
            current.text,
        ));
    }
    write_atomic(&absolute, &after)
        .map_err(|err| MemoryStoreError::new(MemoryStoreErrorCode::Path, 500, err))?;
    let hash = hash_memory_text(&after);
    Ok(MemoryWriteResult {
        path: path.to_owned(),
        before: current.exists.then_some(current.text),
        after,
        hash,
    })
}

/// `deleteMemoryDoc` (`server/memory-store.ts:257-266`).
pub fn delete_memory_doc(
    data_dir: &Path,
    bot_id: &str,
    path: &str,
) -> Result<(String, Option<String>), MemoryStoreError> {
    let doc = parse_memory_path(path)?;
    if doc.kind == MemoryDocKind::Index {
        return Err(MemoryStoreError::new(
            MemoryStoreErrorCode::Forbidden,
            400,
            "MEMORY.md cannot be deleted — clear its text instead",
        ));
    }
    let absolute = resolve_memory_path(data_dir, bot_id, path)?;
    let current = read_memory_doc(data_dir, bot_id, path)?;
    if current.exists {
        std::fs::remove_file(&absolute).map_err(|err| {
            MemoryStoreError::new(MemoryStoreErrorCode::Path, 500, err.to_string())
        })?;
    }
    Ok((path.to_owned(), current.exists.then_some(current.text)))
}

/// `obsidianUrlFor` (`server/memory-store.ts:270-272`).
pub fn obsidian_url_for(workspace_path: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(workspace_path.as_bytes()).collect();
    // `encodeURIComponent` encodes spaces as `%20`, not `+`.
    format!("obsidian://open?path={}", encoded.replace('+', "%20"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_allowlist_and_symlink_escape_checks() {
        assert_eq!(
            parse_memory_path("MEMORY.md").unwrap().kind,
            MemoryDocKind::Index
        );
        assert_eq!(
            parse_memory_path("memory/projects.md").unwrap().kind,
            MemoryDocKind::Topic
        );
        assert_eq!(
            parse_memory_path("memory/log/2026-11-28.md").unwrap().kind,
            MemoryDocKind::Log
        );
        for bad in [
            "",
            "../MEMORY.md",
            "memory/../x.md",
            "memory/sub/x.md",
            "notes.txt",
        ] {
            assert_eq!(
                parse_memory_path(bad).unwrap_err().code,
                MemoryStoreErrorCode::Path,
                "{bad}"
            );
        }

        let dir = std::env::temp_dir().join(format!("orb-memstore-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bot = "bot-1";
        ensure_workspace(&dir, bot, None).unwrap();
        let written = write_memory_doc(&dir, bot, "memory/notes.md", "hello\n", None).unwrap();
        assert_eq!(written.before, None);
        assert_eq!(written.after, "hello\n");
        let conflict =
            write_memory_doc(&dir, bot, "memory/notes.md", "next\n", Some("badhash")).unwrap_err();
        assert_eq!(conflict.status, 409);
        assert_eq!(conflict.code, MemoryStoreErrorCode::Conflict);
        assert_eq!(
            conflict.current_hash.as_deref(),
            Some(written.hash.as_str())
        );
        let forbidden = delete_memory_doc(&dir, bot, "MEMORY.md").unwrap_err();
        assert_eq!(forbidden.status, 400);
        assert_eq!(forbidden.code, MemoryStoreErrorCode::Forbidden);

        #[cfg(unix)]
        {
            let outside = dir.join("outside.md");
            std::fs::write(&outside, "secret").unwrap();
            let link = workspace_dir(&dir, bot).join("memory").join("link.md");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let err = read_memory_doc(&dir, bot, "memory/link.md").unwrap_err();
            assert_eq!(err.status, 400);
            assert_eq!(err.code, MemoryStoreErrorCode::Path);
            // Symlinked topics must not appear in overview.
            let ov = memory_overview(&dir, bot).unwrap();
            assert!(!ov.topics.iter().any(|t| t.name == "link.md"));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
