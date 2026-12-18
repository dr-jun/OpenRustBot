//! Stored bot presets (`server/presets.ts`, `org-library/presets.json`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::js::{Obj, get_str, utf16_len};
use crate::store::write_atomic_mode;

pub const PRESET_UNAVAILABLE_MESSAGE: &str =
    "That preset is no longer available. Choose another starting role.";
pub const ORG_PRESET_REMOVE_MESSAGE: &str = "Presets from your organization are managed in Admin.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemovePresetOutcome {
    Removed,
    NotFound,
    Organization,
}

fn presets_file(data_dir: &Path) -> PathBuf {
    data_dir.join("org-library").join("presets.json")
}

fn is_valid_preset_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn valid_stored_preset(row: &Value) -> bool {
    let Some(obj) = row.as_object() else {
        return false;
    };
    let str_len = |key: &str, min: usize, max: usize| {
        get_str(obj, key).is_some_and(|s| {
            let n = utf16_len(s);
            n >= min && n <= max
        })
    };
    let Some(id) = get_str(obj, "id") else {
        return false;
    };
    if !is_valid_preset_id(id) {
        return false;
    }
    if !matches!(get_str(obj, "source"), Some("file" | "org")) {
        return false;
    }
    if !str_len("installId", 1, 100)
        || !str_len("packageId", 1, 80)
        || !str_len("packageName", 1, 100)
        || !str_len("release", 1, 30)
        || !str_len("key", 1, 64)
        || !str_len("name", 1, 100)
    {
        return false;
    }
    if !obj.get("bot").is_some_and(Value::is_object) {
        return false;
    }
    if !obj
        .get("addedAt")
        .and_then(Value::as_f64)
        .is_some_and(f64::is_finite)
    {
        return false;
    }
    true
}

fn load_file(file: &Path) -> (Vec<Obj>, Obj) {
    let Ok(raw) = std::fs::read_to_string(file) else {
        return (Vec::new(), Obj::new());
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return (Vec::new(), Obj::new());
    };
    let Some(obj) = parsed.as_object() else {
        return (Vec::new(), Obj::new());
    };
    if obj.get("version") != Some(&json!(1)) {
        return (Vec::new(), Obj::new());
    }
    let Some(presets_arr) = obj.get("presets").and_then(Value::as_array) else {
        return (Vec::new(), Obj::new());
    };
    let presets: Vec<Obj> = presets_arr
        .iter()
        .filter(|row| valid_stored_preset(row))
        .filter_map(|row| row.as_object().cloned())
        .collect();
    let content = obj
        .get("content")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    (presets, content)
}

/// `listBotPresets` (`server/presets.ts:308-336`) for a personal place with no withdrawn org installs.
pub fn list_bot_presets(data_dir: &Path) -> Vec<Value> {
    let (presets, content) = load_file(&presets_file(data_dir));
    let mut org_items: Vec<(String, String, Value)> = Vec::new();
    let mut file_items: Vec<(f64, Value)> = Vec::new();
    for row in presets {
        let source = get_str(&row, "source").unwrap_or("");
        let install_id = get_str(&row, "installId").unwrap_or("");
        let install_content = content.get(install_id).and_then(Value::as_object);
        let wanted_skills: HashSet<&str> = row
            .get("skills")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let wanted_playbooks: HashSet<&str> = row
            .get("playbooks")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let skills: Vec<Value> = install_content
            .and_then(|c| c.get("skills"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .filter(|s| get_str(s, "name").is_some_and(|n| wanted_skills.contains(n)))
                    .map(|s| {
                        json!({
                            "name": get_str(s, "name").unwrap_or(""),
                            "description": get_str(s, "description").unwrap_or(""),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let playbooks: Vec<Value> = install_content
            .and_then(|c| c.get("playbooks"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .filter(|p| get_str(p, "key").is_some_and(|k| wanted_playbooks.contains(k)))
                    .filter_map(|p| get_str(p, "name").map(|n| json!(n)))
                    .collect()
            })
            .unwrap_or_default();
        let notes: Vec<Value> = row
            .get("seed")
            .and_then(|s| s.get("memory"))
            .and_then(Value::as_object)
            .map(|m| m.keys().map(|k| json!(k)).collect())
            .unwrap_or_default();

        let mut out = Obj::new();
        out.insert("id".into(), row.get("id").cloned().unwrap_or(Value::Null));
        out.insert("source".into(), json!(source));
        out.insert("key".into(), row.get("key").cloned().unwrap_or(Value::Null));
        out.insert(
            "name".into(),
            row.get("name").cloned().unwrap_or(Value::Null),
        );
        if let Some(desc) = get_str(&row, "description").filter(|s| !s.is_empty()) {
            out.insert("description".into(), json!(desc));
        }
        out.insert(
            "packageName".into(),
            row.get("packageName").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "release".into(),
            row.get("release").cloned().unwrap_or(Value::Null),
        );
        let pub_name = get_str(&row, "publisherName").unwrap_or("").to_owned();
        if source == "org" && !pub_name.is_empty() {
            out.insert("publisherName".into(), json!(pub_name));
        }
        out.insert(
            "bot".into(),
            row.get("bot").cloned().unwrap_or_else(|| json!({})),
        );
        out.insert("skills".into(), Value::Array(skills));
        out.insert("skillsEnabled".into(), Value::Bool(source == "org"));
        out.insert("playbooks".into(), Value::Array(playbooks));
        out.insert("notes".into(), Value::Array(notes));

        let name = get_str(&row, "name").unwrap_or("").to_owned();
        let added_at = row.get("addedAt").and_then(Value::as_f64).unwrap_or(0.0);
        if source == "org" {
            org_items.push((pub_name, name, Value::Object(out)));
        } else {
            file_items.push((added_at, Value::Object(out)));
        }
    }
    org_items.sort_by(|a, b| {
        a.0.to_lowercase()
            .cmp(&b.0.to_lowercase())
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
            .then_with(|| a.1.cmp(&b.1))
    });
    file_items.sort_by(|a, b| b.0.total_cmp(&a.0));
    org_items
        .into_iter()
        .map(|(_, _, v)| v)
        .chain(file_items.into_iter().map(|(_, v)| v))
        .collect()
}

pub fn has_preset(data_dir: &Path, id: &str) -> bool {
    let (presets, _) = load_file(&presets_file(data_dir));
    presets.iter().any(|row| get_str(row, "id") == Some(id))
}

/// `removeFilePreset(id)` (`server/presets.ts`).
pub fn remove_file_preset(data_dir: &Path, id: &str) -> Result<RemovePresetOutcome, String> {
    let file = presets_file(data_dir);
    let (mut presets, content) = load_file(&file);
    let Some(pos) = presets
        .iter()
        .position(|row| get_str(row, "id") == Some(id))
    else {
        return Ok(RemovePresetOutcome::NotFound);
    };
    if get_str(&presets[pos], "source") == Some("org") {
        return Ok(RemovePresetOutcome::Organization);
    }
    presets.remove(pos);
    let used: HashSet<String> = presets
        .iter()
        .filter_map(|row| get_str(row, "installId").map(str::to_owned))
        .collect();
    let mut kept_content = Obj::new();
    for (install_id, val) in content {
        if used.contains(&install_id) {
            kept_content.insert(install_id, val);
        }
    }
    let payload = json!({
        "version": 1,
        "presets": presets.into_iter().map(Value::Object).collect::<Vec<_>>(),
        "content": Value::Object(kept_content),
    });
    let text = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("failed to serialize presets.json: {e}"))?;
    write_atomic_mode(&file, &text, 0o600)?;
    Ok(RemovePresetOutcome::Removed)
}
