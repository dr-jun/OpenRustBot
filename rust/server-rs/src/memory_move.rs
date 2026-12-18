//! Moving and merging one memory layer's notes into another (`server/memory-move.ts`).

use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::js::trim;
use crate::memory_journal::journal_file;
use crate::store::write_atomic;
use crate::workspace::{ensure_workspace, is_memory_seed, workspace_dir};

const MOVED_NOTE_REASON: &str =
    "This note was moved from another memory layer and cannot be reverted here.";

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(ft) = entry.file_type() {
            if ft.is_dir() {
                out.extend(files_under(&path));
            } else if ft.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn joined(kept: &str, added: &str) -> String {
    if !trim(kept).is_empty() {
        format!(
            "{}\n\n{}\n",
            kept.trim_end_matches(|c: char| crate::js::is_ws(c)),
            trim(added)
        )
    } else {
        added.to_owned()
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|err| format!("{}: {err}", path.display()))
}

/// `moveMemoryLayer` (`server/memory-move.ts:26-67`): merges `MEMORY.md`, `memory/*`, and journal
/// entries from `from` into `to` (marking moved journal entries non-revertible).
pub fn move_memory_layer(
    data_dir: &Path,
    from: &str,
    to: &str,
    language: Option<&str>,
) -> Result<bool, String> {
    let source = workspace_dir(data_dir, from);
    if !source.exists() {
        return Ok(false);
    }
    let target = ensure_workspace(data_dir, to, language)?;
    let mut moved = false;
    let index = source.join("MEMORY.md");
    let notes = std::fs::read_to_string(&index).unwrap_or_default();
    if !trim(&notes).is_empty() && !is_memory_seed(&notes) {
        let into = target.join("MEMORY.md");
        let kept = std::fs::read_to_string(&into).unwrap_or_default();
        let merged = if is_memory_seed(&kept) {
            notes
        } else {
            joined(&kept, &notes)
        };
        write_atomic(&into, &merged)?;
        let _ = std::fs::remove_file(&index);
        ensure_workspace(data_dir, from, language)?;
        moved = true;
    }
    for file in files_under(&source.join("memory")) {
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if meta.len() == 0 {
            continue;
        }
        let Ok(rel) = file.strip_prefix(&source) else {
            continue;
        };
        let into = target.join(rel);
        if let Some(parent) = into.parent() {
            ensure_private_dir(parent)?;
        }
        if into.exists() {
            let kept = std::fs::read_to_string(&into).unwrap_or_default();
            let added = std::fs::read_to_string(&file).unwrap_or_default();
            write_atomic(&into, &joined(&kept, &added))?;
            let _ = std::fs::remove_file(&file);
        } else {
            std::fs::rename(&file, &into)
                .map_err(|err| format!("rename {}: {err}", file.display()))?;
        }
        moved = true;
    }
    let from_journal = journal_file(data_dir, from);
    if let Ok(raw) = std::fs::read_to_string(&from_journal) {
        let mut rows = Vec::new();
        for line in raw.split('\n').filter(|l| !l.is_empty()) {
            if let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(line) {
                obj.insert("botId".into(), json!(to));
                obj.insert("before".into(), Value::Null);
                obj.insert("canRevert".into(), Value::Bool(false));
                obj.insert("revertUnavailableReason".into(), json!(MOVED_NOTE_REASON));
                if let Ok(encoded) = serde_json::to_string(&Value::Object(obj)) {
                    rows.push(encoded);
                }
            }
        }
        let journal_dir = data_dir.join("memory-journal");
        ensure_private_dir(&journal_dir)?;
        if !rows.is_empty() {
            let mut options = std::fs::OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut out = options
                .open(journal_file(data_dir, to))
                .map_err(|err| err.to_string())?;
            out.write_all(format!("{}\n", rows.join("\n")).as_bytes())
                .map_err(|err| err.to_string())?;
            moved = true;
        }
        let _ = std::fs::remove_file(&from_journal);
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_index_topics_and_marks_moved_journal_non_revertible() {
        let dir = std::env::temp_dir().join(format!("orb-memmove-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        ensure_workspace(&dir, "from", None).unwrap();
        ensure_workspace(&dir, "to", None).unwrap();
        write_atomic(
            &workspace_dir(&dir, "from").join("MEMORY.md"),
            "- From note\n",
        )
        .unwrap();
        write_atomic(
            &workspace_dir(&dir, "from").join("memory").join("t.md"),
            "Topic A\n",
        )
        .unwrap();
        ensure_private_dir(&dir.join("memory-journal")).unwrap();
        write_atomic(
            &journal_file(&dir, "from"),
            "{\"id\":\"1\",\"at\":1,\"botId\":\"from\",\"path\":\"MEMORY.md\",\"kind\":\"edited\",\"before\":\"old\",\"canRevert\":true}\n",
        )
        .unwrap();

        assert!(move_memory_layer(&dir, "from", "to", None).unwrap());
        let to_index =
            std::fs::read_to_string(workspace_dir(&dir, "to").join("MEMORY.md")).unwrap();
        assert_eq!(to_index, "- From note\n");
        let to_topic =
            std::fs::read_to_string(workspace_dir(&dir, "to").join("memory").join("t.md")).unwrap();
        assert_eq!(to_topic, "Topic A\n");
        let moved_journal = std::fs::read_to_string(journal_file(&dir, "to")).unwrap();
        let row: Value = serde_json::from_str(moved_journal.trim()).unwrap();
        assert_eq!(row["botId"], "to");
        assert_eq!(row["canRevert"], false);
        assert!(row["before"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
