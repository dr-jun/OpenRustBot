//! Facts bots added to About me on their own (`server/profile-learned.ts`).
//! Kept in `<DATA_DIR>/profile-learned.json` (`0600`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::js::{Obj, WS, new_id, slice_utf16, trim};
use crate::memory_upkeep::entries::{fact_identity, fold_for_match, passage_matcher};
use crate::redact::redact_secrets_in_text;
use crate::store::write_atomic;

const MAX_KEPT: usize = 200;
const MAX_REMOVED: usize = 500;
const MAX_FORGOTTEN: usize = 200;
const TEXT_MAX: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearnedFact {
    pub id: String,
    pub text: String,
    pub line: String,
    pub bot_id: String,
    pub bot_name: String,
    pub at: i64,
}

impl LearnedFact {
    pub fn to_value(&self) -> Value {
        let mut map = Obj::new();
        map.insert("id".into(), json!(self.id));
        map.insert("text".into(), json!(self.text));
        map.insert("line".into(), json!(self.line));
        map.insert("botId".into(), json!(self.bot_id));
        map.insert("botName".into(), json!(self.bot_name));
        map.insert("at".into(), json!(self.at));
        Value::Object(map)
    }
}

#[derive(Debug, Default)]
struct LearnedFile {
    learned: Vec<LearnedFact>,
    removed: Vec<String>,
    forgotten: Vec<String>,
}

fn file_path(data_dir: &Path) -> PathBuf {
    data_dir.join("profile-learned.json")
}

fn load(data_dir: &Path) -> LearnedFile {
    let Ok(text) = std::fs::read_to_string(file_path(data_dir)) else {
        return LearnedFile::default();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return LearnedFile::default();
    };
    let learned = parsed
        .get("learned")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let obj = item.as_object()?;
                    Some(LearnedFact {
                        id: obj.get("id")?.as_str()?.to_owned(),
                        text: obj.get("text")?.as_str()?.to_owned(),
                        line: obj.get("line")?.as_str()?.to_owned(),
                        bot_id: obj.get("botId")?.as_str()?.to_owned(),
                        bot_name: obj.get("botName")?.as_str()?.to_owned(),
                        at: obj.get("at")?.as_f64()? as i64,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let removed = parsed
        .get("removed")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let forgotten = parsed
        .get("forgotten")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    LearnedFile {
        learned,
        removed,
        forgotten,
    }
}

fn save(data_dir: &Path, file: &LearnedFile) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(data_dir)
        .map_err(|err| format!("{}: {err}", data_dir.display()))?;
    let mut root = Obj::new();
    root.insert(
        "learned".into(),
        Value::Array(file.learned.iter().map(LearnedFact::to_value).collect()),
    );
    root.insert("removed".into(), json!(file.removed));
    root.insert("forgotten".into(), json!(file.forgotten));
    let pretty =
        serde_json::to_string_pretty(&Value::Object(root)).map_err(|err| err.to_string())?;
    write_atomic(&file_path(data_dir), &format!("{pretty}\n"))
}

/// `listLearnedFacts` (`server/profile-learned.ts:56-58`): newest first (reversed).
pub fn list_learned_facts(data_dir: &Path) -> Vec<LearnedFact> {
    let mut items = load(data_dir).learned;
    items.reverse();
    items
}

fn collapse_ws(s: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(&format!("[{WS}]+")).expect("ws regex"));
    re.replace_all(s, " ").into_owned()
}

pub fn about_me_line(text: &str, bot_name: &str, today: &str) -> String {
    let cleaned = collapse_ws(&bot_name.replace('·', "-"));
    let name = slice_utf16(trim(&cleaned), 0, 60);
    format!("- {today} · learned by {name} · {text}")
}

pub(crate) fn strip_learned_prefix(line: &str) -> &str {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(&format!(
            r"^[{WS}]*-[{WS}]*[0-9]{{4}}-[0-9]{{2}}-[0-9]{{2}} · learned by [^·\n]* · "
        ))
        .expect("learned prefix regex")
    });
    match re.find(line) {
        Some(m) => &line[m.end()..],
        None => line,
    }
}

fn line_identity(line: &str) -> String {
    fact_identity(strip_learned_prefix(line))
}

fn is_forgotten_in(file: &LearnedFile, text: &str) -> bool {
    file.forgotten
        .iter()
        .filter_map(|p| passage_matcher(p))
        .any(|m| m.matches(text))
}

/// `planLearned` (`server/profile-learned.ts:71-84`).
pub fn plan_learned(
    data_dir: &Path,
    bot_id: &str,
    bot_name: &str,
    texts: &[String],
    about_me: &str,
    today: &str,
    now_ms: i64,
) -> Vec<LearnedFact> {
    let file = load(data_dir);
    let mut known: HashSet<String> = file.removed.iter().cloned().collect();
    for line in about_me.split('\n') {
        known.insert(line_identity(line));
    }
    let mut out = Vec::new();
    for raw in texts {
        let cleaned = collapse_ws(raw);
        let redacted = redact_secrets_in_text(trim(&cleaned));
        let text = slice_utf16(&redacted, 0, TEXT_MAX).to_owned();
        let key = fact_identity(&text);
        if key.is_empty() || known.contains(&key) || is_forgotten_in(&file, &text) {
            continue;
        }
        known.insert(key);
        let line = about_me_line(&text, bot_name, today);
        out.push(LearnedFact {
            id: new_id(),
            text,
            line,
            bot_id: bot_id.to_owned(),
            bot_name: bot_name.to_owned(),
            at: now_ms,
        });
    }
    out
}

/// `commitLearned` (`server/profile-learned.ts:86-91`).
pub fn commit_learned(data_dir: &Path, facts: &[LearnedFact]) -> Result<(), String> {
    if facts.is_empty() {
        return Ok(());
    }
    let mut file = load(data_dir);
    file.learned.extend(facts.iter().cloned());
    if file.learned.len() > MAX_KEPT {
        let drop = file.learned.len() - MAX_KEPT;
        file.learned.drain(..drop);
    }
    save(data_dir, &file)
}

/// `appendAboutMe` (`server/profile-learned.ts:93-98`).
pub fn append_about_me(about_me: &str, lines: &[String], max_chars: usize) -> Option<String> {
    if lines.is_empty() {
        return Some(about_me.to_owned());
    }
    let base = about_me.trim_end_matches(|c: char| crate::js::is_ws(c));
    let next = if base.is_empty() {
        lines.join("\n")
    } else {
        format!("{base}\n{}", lines.join("\n"))
    };
    (crate::js::utf16_len(&next) <= max_chars).then_some(next)
}

/// `rememberForgotten` (`server/profile-learned.ts:110-118`).
pub fn remember_forgotten<F: Fn(&str) -> bool>(
    data_dir: &Path,
    passage: &str,
    mentions: F,
) -> Result<(), String> {
    let mut file = load(data_dir);
    let mut kept = Vec::new();
    for fact in file.learned {
        if mentions(&fact.text) {
            file.removed.push(fact_identity(&fact.text));
        } else {
            kept.push(fact);
        }
    }
    file.learned = kept;
    if file.removed.len() > MAX_REMOVED {
        let drop = file.removed.len() - MAX_REMOVED;
        file.removed.drain(..drop);
    }
    let folded = fold_for_match(passage);
    file.forgotten.retain(|item| item != &folded);
    file.forgotten.push(folded);
    if file.forgotten.len() > MAX_FORGOTTEN {
        let drop = file.forgotten.len() - MAX_FORGOTTEN;
        file.forgotten.drain(..drop);
    }
    save(data_dir, &file)
}

/// `clearForgotten` (`server/profile-learned.ts:121-126`).
pub fn clear_forgotten(data_dir: &Path, text: &str) -> Result<(), String> {
    let mut file = load(data_dir);
    let before = file.forgotten.len();
    file.forgotten
        .retain(|passage| !passage_matcher(passage).is_some_and(|m| m.matches(text)));
    if file.forgotten.len() == before {
        return Ok(());
    }
    let id = fact_identity(text);
    file.removed.retain(|item| item != &id);
    save(data_dir, &file)
}

/// `removeLearned` (`server/profile-learned.ts:129-142`): saves `aboutMe` before updating
/// `profile-learned.json` so a failed profile save leaves the fact retryable.
pub fn remove_learned<F: FnOnce(&str) -> Result<(), String>>(
    data_dir: &Path,
    id: &str,
    about_me: &str,
    save_about_me: F,
) -> Result<Option<(LearnedFact, String)>, String> {
    let mut file = load(data_dir);
    let Some(pos) = file.learned.iter().position(|f| f.id == id) else {
        return Ok(None);
    };
    let fact = file.learned[pos].clone();
    let mut lines: Vec<&str> = about_me.split('\n').collect();
    if let Some(at) = lines.iter().position(|line| *line == fact.line) {
        lines.remove(at);
    }
    let next = lines.join("\n");
    if next != about_me {
        save_about_me(&next)?;
    }
    file.learned.retain(|f| f.id != id);
    file.removed.push(fact_identity(&fact.text));
    if file.removed.len() > MAX_REMOVED {
        let drop = file.removed.len() - MAX_REMOVED;
        file.removed.drain(..drop);
    }
    save(data_dir, &file)?;
    Ok(Some((fact, next)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_commit_list_and_remove_learned_round_trip() {
        let dir = std::env::temp_dir().join(format!("orb-learned-{}", uuid::Uuid::new_v4()));
        let planned = plan_learned(
            &dir,
            "bot-1",
            "Helper",
            &["Prefers dark mode".into(), "Prefers dark mode".into()],
            "Intro line.",
            "2026-11-28",
            1_790_000_000_000,
        );
        assert_eq!(planned.len(), 1);
        commit_learned(&dir, &planned).unwrap();
        let listed = list_learned_facts(&dir);
        assert_eq!(listed.len(), 1);
        let about = append_about_me("Intro line.", &[listed[0].line.clone()], 24_000).unwrap();
        let mut saved = String::new();
        let removed = remove_learned(&dir, &listed[0].id, &about, |text| {
            saved = text.to_owned();
            Ok(())
        })
        .unwrap()
        .unwrap();
        assert_eq!(removed.1, "Intro line.");
        assert_eq!(saved, "Intro line.");
        assert!(list_learned_facts(&dir).is_empty());
        // Removed fact is tombstoned and won't be planned again.
        let again = plan_learned(
            &dir,
            "bot-1",
            "Helper",
            &["Prefers dark mode".into()],
            "Intro line.",
            "2026-11-29",
            1_790_000_100_000,
        );
        assert!(again.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
