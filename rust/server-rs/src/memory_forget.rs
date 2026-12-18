//! Removing forgotten notes across `MEMORY.md` and topic files (`server/memory-forget.ts`).

use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;

use crate::js::{Obj, WS, get, get_str, trim, truthy};
use crate::memory_upkeep::entries::parse_memory_entries;
use crate::memory_upkeep::files::MemoryFiles;
use crate::workspace::{is_memory_seed, list_memory_topics, workspace_dir};

pub const PREFERENCE_CHARS: usize = 300;

fn strip_bullet(line: &str) -> &str {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(&format!(r"^[{WS}]*(?:[-*•]|[0-9]+[.)])[{WS}]+")).expect("bullet regex")
    });
    match re.find(line) {
        Some(m) => &line[m.end()..],
        None => line,
    }
}

/// `withoutMentions` (`server/memory-forget.ts:13-37`): drops dated entries and plain bullets
/// mentioning the forgotten passage while preserving headings, blank lines, and frontmatter.
pub fn without_mentions<F: Fn(&str) -> bool>(text: &str, mentions: F) -> (String, Vec<String>) {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut drop = HashSet::new();
    let mut entry_lines = HashSet::new();
    let mut removed = Vec::new();
    for entry in parse_memory_entries(text) {
        for line in entry.line..entry.end {
            entry_lines.insert(line);
        }
        let mut combined = vec![entry.body.as_str()];
        for &cont in &lines[(entry.line + 1).min(lines.len())..entry.end.min(lines.len())] {
            combined.push(cont);
        }
        if !mentions(&combined.join("\n")) {
            continue;
        }
        for line in entry.line..entry.end {
            drop.insert(line);
        }
        removed.push(entry.body);
    }
    let mut frontmatter = lines.first().is_some_and(|line| trim(line) == "---");
    for (index, &line) in lines.iter().enumerate() {
        if index > 0 && frontmatter && trim(line) == "---" {
            frontmatter = false;
            continue;
        }
        if frontmatter || entry_lines.contains(&index) || trim(line).starts_with('#') {
            continue;
        }
        let stripped = strip_bullet(line).replace("~~", "");
        let bare = trim(&stripped);
        if bare.is_empty() || !mentions(bare) {
            continue;
        }
        drop.insert(index);
        removed.push(bare.to_owned());
    }
    let kept: Vec<&str> = lines
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !drop.contains(index))
        .map(|(_, line)| line)
        .collect();
    (kept.join("\n"), removed)
}

/// `forgetInNotes` (`server/memory-forget.ts:48-67`).
pub fn forget_in_notes<F: Fn(&str) -> bool>(
    files: &MemoryFiles<'_>,
    bot_id: &str,
    now_ms: i64,
    mentions: F,
) -> Result<Vec<String>, String> {
    let mut removed = Vec::new();
    let root = workspace_dir(files.data_dir, bot_id);
    if let Ok(index) = std::fs::read_to_string(root.join("MEMORY.md"))
        && !is_memory_seed(&index)
    {
        let (kept, dropped) = without_mentions(&index, &mentions);
        if !dropped.is_empty() {
            files.write_memory_file(bot_id, &kept, now_ms)?;
            removed.extend(dropped);
        }
    }
    for topic in list_memory_topics(files.data_dir, bot_id) {
        let Ok(text) = std::fs::read_to_string(root.join("memory").join(&topic.name)) else {
            continue;
        };
        let (kept, dropped) = without_mentions(&text, &mentions);
        if !dropped.is_empty() {
            files.write_memory_topic(bot_id, &topic.name, &kept, now_ms)?;
            removed.extend(dropped);
        }
    }
    Ok(removed)
}

/// `ownersOwnAsk` (`server/memory-forget.ts:70-73`).
pub fn owners_own_ask(path: &[Obj]) -> bool {
    let Some(asked) = path
        .iter()
        .rev()
        .find(|m| get_str(m, "role") == Some("user") && get_str(m, "kind") == Some("text"))
    else {
        return false;
    };
    !truthy(get(asked, "sender")) && !truthy(get(asked, "peerAsk"))
}

pub fn forget_in_notes_plain<F: Fn(&str) -> bool>(
    data_dir: &Path,
    tz: &jiff::tz::TimeZone,
    bot_id: &str,
    now_ms: i64,
    mentions: F,
) -> Result<Vec<String>, String> {
    let files = MemoryFiles {
        data_dir,
        db: None,
        tz,
    };
    forget_in_notes(&files, bot_id, now_ms, mentions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_upkeep::entries::passage_matcher;

    #[test]
    fn preserves_frontmatter_and_headings_while_dropping_matching_notes() {
        let matcher = passage_matcher("coffee").unwrap();
        let topic = "---\ntitle: Coffee notes\n---\n# Coffee\n- 2026-11-28 · Drinks black coffee\n- Prefers tea\n";
        let (next, removed) = without_mentions(topic, |s| matcher.matches(s));
        assert_eq!(removed, vec!["Drinks black coffee".to_owned()]);
        assert!(next.contains("title: Coffee notes"));
        assert!(next.contains("# Coffee"));
        assert!(next.contains("- Prefers tea"));
        assert!(!next.contains("black coffee"));
    }

    #[test]
    fn owners_own_ask_rejects_sender_and_peer_ask() {
        let own = serde_json::json!({"role":"user","kind":"text","text":"hi"})
            .as_object()
            .unwrap()
            .clone();
        let peer = serde_json::json!({"role":"user","kind":"text","peerAsk":true})
            .as_object()
            .unwrap()
            .clone();
        let other = serde_json::json!({"role":"user","kind":"text","sender":{"name":"Bob"}})
            .as_object()
            .unwrap()
            .clone();
        assert!(owners_own_ask(&[own]));
        assert!(!owners_own_ask(&[peer]));
        assert!(!owners_own_ask(&[other]));
    }
}
