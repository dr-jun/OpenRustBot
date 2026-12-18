//! Per-bot memory change journal (`<DATA_DIR>/memory-journal/<botId>.ndjson`, `server/memory-journal.ts`).
//!
//! Kept outside the workspace so a bot cannot rewrite its own audit trail. Records `unifiedDiff`
//! and SHA-256 hashes (`hashMemoryText`) for turn-end daily log appends (`journalTurnWrite`) and
//! turn-boundary memory diffs (`beginMemoryTurn` / `endMemoryTurn`).

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::js::{Obj, new_id, now_ms, slice_utf16, stringify, utf16_len};
use crate::memory_store::{
    MEMORY_INDEX, MemoryDoc, MemoryStoreError, delete_memory_doc, write_memory_doc,
};
use crate::redact::redact_secrets_in_text;
use crate::workspace::{memory_files_on_disk, workspace_dir};

pub const DIFF_CAP: usize = 8_000;
pub const BEFORE_CAP: usize = 512 * 1024;
pub const MAX_JOURNAL_READ_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_ROWS: usize = 500;
const LCS_CELL_CAP: usize = 4_000_000;
const CONTEXT: usize = 2;

/// `hashMemoryText` (`server/memory-store.ts:104-106`): lowercase hex SHA-256 of UTF-8 bytes.
pub fn hash_memory_text(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// `journalFile` (`server/memory-journal.ts:52-54`).
pub fn journal_file(data_dir: &Path, bot_id: &str) -> PathBuf {
    data_dir
        .join("memory-journal")
        .join(format!("{bot_id}.ndjson"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedDiff {
    pub text: String,
    pub added: usize,
    pub removed: usize,
    pub truncated: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tag {
    Same,
    Del,
    Add,
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

fn edit_script<'a>(full_a: &[&'a str], full_b: &[&'a str]) -> Vec<(Tag, &'a str)> {
    if full_a.len().saturating_mul(full_b.len()) > LCS_CELL_CAP {
        let mut ops = Vec::with_capacity(full_a.len() + full_b.len());
        for &line in full_a {
            ops.push((Tag::Del, line));
        }
        for &line in full_b {
            ops.push((Tag::Add, line));
        }
        return ops;
    }
    let mut shared = 0usize;
    while shared < full_a.len() && shared < full_b.len() && full_a[shared] == full_b[shared] {
        shared += 1;
    }
    let mut ops: Vec<(Tag, &'a str)> = full_a[..shared]
        .iter()
        .map(|&line| (Tag::Same, line))
        .collect();
    let a = &full_a[shared..];
    let b = &full_b[shared..];
    let rows = a.len() + 1;
    let cols = b.len() + 1;
    let mut table = vec![0u32; rows * cols];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            table[i * cols + j] = if a[i] == b[j] {
                table[(i + 1) * cols + j + 1] + 1
            } else {
                table[(i + 1) * cols + j].max(table[i * cols + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            ops.push((Tag::Same, a[i]));
            i += 1;
            j += 1;
        } else if table[(i + 1) * cols + j] >= table[i * cols + j + 1] {
            ops.push((Tag::Del, a[i]));
            i += 1;
        } else {
            ops.push((Tag::Add, b[j]));
            j += 1;
        }
    }
    while i < a.len() {
        ops.push((Tag::Del, a[i]));
        i += 1;
    }
    while j < b.len() {
        ops.push((Tag::Add, b[j]));
        j += 1;
    }
    ops
}

/// Port of `unifiedDiff` (`server/memory-journal.ts:110-159`).
pub fn unified_diff(before: &str, after: &str, path: &str, cap: usize) -> UnifiedDiff {
    if before == after {
        return UnifiedDiff {
            text: String::new(),
            added: 0,
            removed: 0,
            truncated: false,
        };
    }
    let a = split_lines(before);
    let b = split_lines(after);
    let ops = edit_script(&a, &b);
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut changes = Vec::new();
    for (k, (tag, _)) in ops.iter().enumerate() {
        match tag {
            Tag::Add => {
                added += 1;
                changes.push(k);
            }
            Tag::Del => {
                removed += 1;
                changes.push(k);
            }
            Tag::Same => {}
        }
    }
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    let mut index = 0usize;
    while index < changes.len() {
        let mut last_change = changes[index];
        let mut next = index + 1;
        while next < changes.len() && changes[next] - last_change <= CONTEXT * 2 + 1 {
            last_change = changes[next];
            next += 1;
        }
        let start = changes[index].saturating_sub(CONTEXT);
        let end = (last_change + CONTEXT).min(ops.len().saturating_sub(1));
        hunks.push((start, end));
        index = next;
    }
    let mut lines: Vec<String> = vec![format!("--- a/{path}"), format!("+++ b/{path}")];
    let mut old_line = 1usize;
    let mut new_line = 1usize;
    let mut cursor = 0usize;
    for (start, end) in hunks {
        while cursor < start {
            if ops[cursor].0 != Tag::Add {
                old_line += 1;
            }
            if ops[cursor].0 != Tag::Del {
                new_line += 1;
            }
            cursor += 1;
        }
        let slice = &ops[start..=end];
        let old_count = slice.iter().filter(|(tag, _)| *tag != Tag::Add).count();
        let new_count = slice.iter().filter(|(tag, _)| *tag != Tag::Del).count();
        let old_anchor = if old_count > 0 {
            old_line
        } else {
            old_line.saturating_sub(1)
        };
        let new_anchor = if new_count > 0 {
            new_line
        } else {
            new_line.saturating_sub(1)
        };
        lines.push(format!(
            "@@ -{old_anchor},{old_count} +{new_anchor},{new_count} @@"
        ));
        for &(tag, line) in slice {
            let prefix = match tag {
                Tag::Same => ' ',
                Tag::Del => '-',
                Tag::Add => '+',
            };
            lines.push(format!("{prefix}{line}"));
        }
        while cursor <= end {
            if ops[cursor].0 != Tag::Add {
                old_line += 1;
            }
            if ops[cursor].0 != Tag::Del {
                new_line += 1;
            }
            cursor += 1;
        }
    }
    let mut text = lines.join("\n");
    let mut truncated = false;
    if utf16_len(&text) > cap {
        text = format!("{}\n… (diff cut here)", slice_utf16(&text, 0, cap));
        truncated = true;
    }
    UnifiedDiff {
        text,
        added,
        removed,
        truncated,
    }
}

#[derive(Default)]
pub struct MemoryJournal {
    baselines: HashMap<String, HashMap<String, String>>,
    baseline_stats: HashMap<String, HashMap<String, (i64, i64)>>,
    turn_bots: HashMap<String, Vec<String>>,
}

impl MemoryJournal {
    fn advance_baseline(&mut self, bot_id: &str, path: &str, after: Option<&str>) {
        let baseline = self.baselines.entry(bot_id.to_owned()).or_default();
        match after {
            None => {
                baseline.remove(path);
            }
            Some(text) => {
                baseline.insert(path.to_owned(), text.to_owned());
            }
        }
    }

    fn current_docs(&mut self, data_dir: &Path, bot_id: &str) -> Vec<(String, String)> {
        let files = memory_files_on_disk(data_dir, bot_id);
        let dir = workspace_dir(data_dir, bot_id);
        let mut seen = HashSet::new();
        let mut docs = Vec::new();
        for file in files {
            seen.insert(file.path.clone());
            let cached = self
                .baseline_stats
                .get(bot_id)
                .and_then(|m| m.get(&file.path))
                .copied();
            let known = self
                .baselines
                .get(bot_id)
                .and_then(|m| m.get(&file.path))
                .cloned();
            if cached == Some((file.mtime_ms, file.bytes))
                && let Some(text) = known
            {
                docs.push((file.path, text));
                continue;
            }
            match std::fs::read_to_string(dir.join(&file.path)) {
                Ok(text) => {
                    self.baseline_stats
                        .entry(bot_id.to_owned())
                        .or_default()
                        .insert(file.path.clone(), (file.mtime_ms, file.bytes));
                    docs.push((file.path, text));
                }
                Err(_) => {
                    if let Some(text) = known {
                        docs.push((file.path, text));
                    }
                }
            }
        }
        if let Some(stats) = self.baseline_stats.get_mut(bot_id) {
            stats.retain(|path, _| seen.contains(path));
        }
        docs
    }

    /// Port of `recordMemoryChange` (`server/memory-journal.ts:279-320`).
    #[allow(clippy::too_many_arguments)]
    pub fn record_change(
        &mut self,
        data_dir: &Path,
        bot_id: &str,
        path: &str,
        actor: &str,
        via: &str,
        thread_id: Option<&str>,
        before: Option<&str>,
        after: Option<&str>,
    ) -> Option<Obj> {
        if before == after {
            return None;
        }
        self.advance_baseline(bot_id, path, after);
        let kind = match (before, after) {
            (None, _) => "created",
            (_, None) => "deleted",
            _ => "edited",
        };
        let diff = unified_diff(before.unwrap_or(""), after.unwrap_or(""), path, DIFF_CAP);
        let mut kept_before: Option<String> = None;
        let mut can_revert = true;
        let mut revert_reason: Option<&'static str> = None;
        if let Some(prev) = before {
            if prev.len() > BEFORE_CAP {
                can_revert = false;
                revert_reason = Some(
                    "The earlier version was too large to keep, so this change cannot be reverted.",
                );
            } else {
                let redacted = redact_secrets_in_text(prev);
                if redacted != prev {
                    can_revert = false;
                    revert_reason = Some(
                        "The earlier version contained sensitive text that was hidden, so it cannot be restored exactly.",
                    );
                }
                kept_before = Some(redacted);
            }
        }
        let mut entry = Obj::new();
        entry.insert("id".into(), json!(new_id()));
        entry.insert("at".into(), json!(now_ms()));
        entry.insert("botId".into(), json!(bot_id));
        entry.insert("path".into(), json!(path));
        entry.insert("actor".into(), json!(actor));
        entry.insert("via".into(), json!(via));
        entry.insert("kind".into(), json!(kind));
        entry.insert(
            "beforeHash".into(),
            before.map_or(Value::Null, |t| json!(hash_memory_text(t))),
        );
        entry.insert(
            "afterHash".into(),
            after.map_or(Value::Null, |t| json!(hash_memory_text(t))),
        );
        entry.insert(
            "before".into(),
            kept_before.map_or(Value::Null, Value::String),
        );
        entry.insert("diff".into(), json!(redact_secrets_in_text(&diff.text)));
        entry.insert("added".into(), json!(diff.added));
        entry.insert("removed".into(), json!(diff.removed));
        entry.insert("canRevert".into(), Value::Bool(can_revert));
        if let Some(tid) = thread_id.filter(|s| !s.is_empty()) {
            entry.insert("threadId".into(), json!(tid));
        }
        if let Some(reason) = revert_reason {
            entry.insert("revertUnavailableReason".into(), json!(reason));
        }
        let line = format!("{}\n", stringify(&Value::Object(entry.clone())));
        if let Err(err) = append_journal_line(data_dir, bot_id, &line) {
            eprintln!("memory-journal: could not append for {bot_id}: {err}");
        }
        Some(entry)
    }

    fn reconcile(
        &mut self,
        data_dir: &Path,
        bot_id: &str,
        actor: &str,
        via: &str,
        thread_id: Option<&str>,
        unknown_is_new: bool,
    ) -> Vec<Obj> {
        let docs = self.current_docs(data_dir, bot_id);
        let doc_paths: HashSet<String> = docs.iter().map(|(p, _)| p.clone()).collect();
        let mut rows = Vec::new();
        for (path, text) in docs {
            let known = self
                .baselines
                .get(bot_id)
                .and_then(|m| m.get(&path))
                .cloned();
            if known.as_deref() == Some(text.as_str()) {
                continue;
            }
            if known.is_none() && !unknown_is_new {
                self.baselines
                    .entry(bot_id.to_owned())
                    .or_default()
                    .insert(path, text);
                continue;
            }
            if let Some(row) = self.record_change(
                data_dir,
                bot_id,
                &path,
                actor,
                via,
                thread_id,
                known.as_deref(),
                Some(&text),
            ) {
                rows.push(row);
            }
        }
        let deleted: Vec<(String, String)> = self
            .baselines
            .get(bot_id)
            .map(|m| {
                m.iter()
                    .filter(|(p, _)| !doc_paths.contains(*p))
                    .map(|(p, t)| (p.clone(), t.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (path, prev) in deleted {
            if let Some(row) = self.record_change(
                data_dir,
                bot_id,
                &path,
                actor,
                via,
                thread_id,
                Some(&prev),
                None,
            ) {
                rows.push(row);
            }
        }
        rows
    }

    /// Port of `beginMemoryTurn` (`server/memory-journal.ts:442-454`).
    pub fn begin_turn(&mut self, data_dir: &Path, bot_id: &str, thread_id: &str) {
        let bots = self.turn_bots.entry(thread_id.to_owned()).or_default();
        if !bots.iter().any(|id| id == bot_id) {
            bots.push(bot_id.to_owned());
        }
        self.reconcile(data_dir, bot_id, "person", "disk", None, false);
    }

    /// Port of `endMemoryTurn` (`server/memory-journal.ts:456-469`).
    pub fn end_turn(&mut self, data_dir: &Path, thread_id: &str) -> Vec<Obj> {
        let Some(bots) = self.turn_bots.remove(thread_id) else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        for bot_id in bots {
            rows.extend(self.reconcile(data_dir, &bot_id, "bot", "turn", Some(thread_id), true));
        }
        rows
    }

    /// Port of `journalTurnWrite` (`server/memory-journal.ts:472-489`).
    pub fn journal_turn_write<T>(
        &mut self,
        data_dir: &Path,
        bot_id: &str,
        rel_path: &str,
        thread_id: &str,
        write: impl FnOnce() -> T,
    ) -> T {
        let abs = workspace_dir(data_dir, bot_id).join(rel_path);
        let before = match std::fs::read_to_string(&abs) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return write(),
        };
        let result = write();
        if let Ok(after) = std::fs::read_to_string(&abs) {
            let _ = self.record_change(
                data_dir,
                bot_id,
                rel_path,
                "bot",
                "turn",
                Some(thread_id),
                before.as_deref(),
                Some(&after),
            );
        }
        result
    }

    /// Port of `journalMemoryWrite` (`server/memory-journal.ts:329-345`).
    #[allow(clippy::too_many_arguments)]
    pub fn journal_write(
        &mut self,
        data_dir: &Path,
        bot_id: &str,
        path: &str,
        text: &str,
        actor: &str,
        via: &str,
        thread_id: Option<&str>,
        expected_hash: Option<&str>,
    ) -> Result<(MemoryDoc, Option<Obj>), MemoryStoreError> {
        let result = write_memory_doc(data_dir, bot_id, path, text, expected_hash)?;
        let entry = self.record_change(
            data_dir,
            bot_id,
            path,
            actor,
            via,
            thread_id,
            result.before.as_deref(),
            Some(&result.after),
        );
        let doc = MemoryDoc {
            path: path.to_owned(),
            text: result.after,
            hash: result.hash,
            exists: true,
        };
        Ok((doc, entry))
    }

    /// Port of `journalMemoryDelete` (`server/memory-journal.ts:347-350`).
    pub fn journal_delete(
        &mut self,
        data_dir: &Path,
        bot_id: &str,
        path: &str,
        actor: &str,
        via: &str,
        thread_id: Option<&str>,
    ) -> Result<Option<Obj>, MemoryStoreError> {
        let (_, before) = delete_memory_doc(data_dir, bot_id, path)?;
        Ok(self.record_change(
            data_dir,
            bot_id,
            path,
            actor,
            via,
            thread_id,
            before.as_deref(),
            None,
        ))
    }

    /// Port of `revertMemoryChange` (`server/memory-journal.ts:356-375`).
    pub fn revert_change(
        &mut self,
        data_dir: &Path,
        bot_id: &str,
        entry_id: &str,
        thread_id: Option<&str>,
    ) -> RevertResult {
        let rows = read_memory_journal(data_dir, bot_id, MAX_ROWS);
        let Some(entry) = rows
            .into_iter()
            .find(|row| row.get("id").and_then(Value::as_str) == Some(entry_id))
        else {
            return RevertResult::Err {
                status: 404,
                error: "no such memory change".to_owned(),
            };
        };
        if entry.get("canRevert").and_then(Value::as_bool) != Some(true) {
            let reason = entry
                .get("revertUnavailableReason")
                .and_then(Value::as_str)
                .unwrap_or("this change cannot be reverted")
                .to_owned();
            return RevertResult::Err {
                status: 400,
                error: reason,
            };
        }
        let path = entry
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "created" {
            if path == MEMORY_INDEX {
                return match self.journal_write(
                    data_dir, bot_id, &path, "", "person", "revert", thread_id, None,
                ) {
                    Ok((doc, entry)) => RevertResult::Ok { doc, entry },
                    Err(err) => RevertResult::Err {
                        status: err.status,
                        error: err.message,
                    },
                };
            }
            return match self.journal_delete(data_dir, bot_id, &path, "person", "revert", thread_id)
            {
                Ok(entry) => RevertResult::Ok {
                    doc: MemoryDoc {
                        path,
                        text: String::new(),
                        hash: hash_memory_text(""),
                        exists: false,
                    },
                    entry,
                },
                Err(err) => RevertResult::Err {
                    status: err.status,
                    error: err.message,
                },
            };
        }
        let before = entry.get("before").and_then(Value::as_str).unwrap_or("");
        match self.journal_write(
            data_dir, bot_id, &path, before, "person", "revert", thread_id, None,
        ) {
            Ok((doc, entry)) => RevertResult::Ok { doc, entry },
            Err(err) => RevertResult::Err {
                status: err.status,
                error: err.message,
            },
        }
    }

    /// Port of `forgetBotMemoryJournal` (`server/memory-journal.ts:497-504`).
    pub fn forget_bot(&mut self, bot_id: &str) {
        self.baselines.remove(bot_id);
        self.baseline_stats.remove(bot_id);
        self.turn_bots.retain(|_, bots| {
            bots.retain(|id| id != bot_id);
            !bots.is_empty()
        });
    }
}

pub enum RevertResult {
    Ok { doc: MemoryDoc, entry: Option<Obj> },
    Err { status: u16, error: String },
}

fn is_journal_entry(value: &Value) -> bool {
    let Some(row) = value.as_object() else {
        return false;
    };
    row.get("id").is_some_and(Value::is_string)
        && row.get("at").is_some_and(Value::is_number)
        && row.get("path").is_some_and(Value::is_string)
        && row.get("kind").is_some_and(Value::is_string)
}

/// Port of `readMemoryJournal` (`server/memory-journal.ts:213-248`): reads up to the last 8 MiB
/// of `<DATA_DIR>/memory-journal/<botId>.ndjson` in reverse chronological order.
pub fn read_memory_journal(data_dir: &Path, bot_id: &str, limit: usize) -> Vec<Obj> {
    let path = journal_file(data_dir, bot_id);
    let Ok(mut file) = std::fs::File::open(&path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    let size = meta.len();
    let offset = size.saturating_sub(MAX_JOURNAL_READ_BYTES);
    if offset > 0 && file.seek(SeekFrom::Start(offset)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::with_capacity((size - offset) as usize);
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.split('\n').collect();
    let max_rows = limit.clamp(1, MAX_ROWS);
    let start_index = usize::from(offset > 0);
    let mut rows = Vec::new();
    for line in lines[start_index..].iter().rev() {
        if rows.len() >= max_rows {
            break;
        }
        if line.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(line)
            && is_journal_entry(&value)
            && let Value::Object(obj) = value
        {
            rows.push(obj);
        }
    }
    rows
}

fn append_journal_line(data_dir: &Path, bot_id: &str, line: &str) -> std::io::Result<()> {
    let dir = data_dir.join("memory-journal");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    let path = journal_file(data_dir, bot_id);
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_original_on_every_recorded_unified_diff_case() {
        let recorded: Value = serde_json::from_str(include_str!("../tests/data/prompt-cases.json"))
            .expect("recorded prompt cases");
        let mut count = 0usize;
        for case in recorded["unifiedDiff"]
            .as_array()
            .expect("unifiedDiff array")
        {
            let inp = &case["input"];
            let out = &case["output"];
            let got = unified_diff(
                inp["before"].as_str().unwrap(),
                inp["after"].as_str().unwrap(),
                inp["path"].as_str().unwrap(),
                inp["cap"].as_u64().unwrap() as usize,
            );
            assert_eq!(got.text, out["text"].as_str().unwrap(), "diff text {inp}");
            assert_eq!(got.added, out["added"].as_u64().unwrap() as usize);
            assert_eq!(got.removed, out["removed"].as_u64().unwrap() as usize);
            assert_eq!(got.truncated, out["truncated"].as_bool().unwrap());
            count += 1;
        }
        assert_eq!(count, 6);
    }
}
