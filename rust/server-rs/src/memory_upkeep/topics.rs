//! Adding entries to a topic file (`mergeTopicText`, `server/memory-topics.ts:109-148`). Reading a
//! topic's header is [`crate::workspace::parse_topic_header`].

use std::sync::OnceLock;

use regex::Regex;

use super::text::WS;
use crate::js::trim;
use crate::workspace::{parse_topic_header, split_frontmatter};

fn alias_list(aliases: &[String]) -> String {
    format!("[{}]", aliases.join(", "))
}

fn unique_first(aliases: &[String], max: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for alias in aliases {
        if !out.contains(alias) {
            out.push(alias.clone());
        }
    }
    out.truncate(max);
    out
}

/// `text.split(/\r?\n/)`.
fn split_lines(text: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = text.split('\n').collect();
    let last = parts.len() - 1;
    for part in &mut parts[..last] {
        *part = part.strip_suffix('\r').unwrap_or(part);
    }
    parts
}

/// `mergeTopicText`: the topic file's text with `lines` appended. A file that is new or blank gets
/// frontmatter (`title`, `aliases`); one without frontmatter gets it in front of what it holds; one
/// with frontmatter gains the aliases it lacks (compared without case), at most twelve in all.
pub fn merge_topic_text(
    existing: Option<&str>,
    title: &str,
    aliases: &[String],
    lines: &[String],
) -> String {
    static ALIASES_FIELD: OnceLock<Regex> = OnceLock::new();
    static LIST_ITEM: OnceLock<Regex> = OnceLock::new();
    let aliases_field = ALIASES_FIELD
        .get_or_init(|| Regex::new(&format!(r"^aliases[{WS}]*:")).expect("aliases field regex"));
    let list_item = LIST_ITEM
        .get_or_init(|| Regex::new(&format!(r"^[{WS}]*-[{WS}]+")).expect("list item regex"));
    let lines = lines.join("\n");
    let fresh_header = |title: &str| {
        let aliases = unique_first(aliases, 12);
        let alias_line = if aliases.is_empty() {
            String::new()
        } else {
            format!("aliases: {}\n", alias_list(&aliases))
        };
        format!("---\ntitle: {title}\n{alias_line}---\n\n")
    };
    let Some(existing) = existing.filter(|text| !trim(text).is_empty()) else {
        return format!("{}{lines}\n", fresh_header(title));
    };
    let (lead, block) = split_frontmatter(existing);
    let text = match block {
        None => {
            let known_title = parse_topic_header(existing).title;
            format!(
                "{}{existing}",
                fresh_header(known_title.as_deref().unwrap_or(title))
            )
        }
        Some((inner, after)) => {
            let known = parse_topic_header(existing).aliases;
            let lower: Vec<String> = known.iter().map(|alias| alias.to_lowercase()).collect();
            let added: Vec<String> = aliases
                .iter()
                .filter(|alias| !lower.contains(&alias.to_lowercase()))
                .cloned()
                .collect();
            if added.is_empty() {
                existing.to_owned()
            } else {
                let mut merged = known;
                merged.extend(added);
                merged.truncate(12);
                let replacement = format!("aliases: {}", alias_list(&merged));
                let mut body: Vec<String> =
                    split_lines(inner).into_iter().map(str::to_owned).collect();
                match body.iter().position(|line| aliases_field.is_match(line)) {
                    None => body.push(replacement),
                    Some(at) => {
                        let mut end = at + 1;
                        while end < body.len() && list_item.is_match(&body[end]) {
                            end += 1;
                        }
                        body.splice(at..end, [replacement]);
                    }
                }
                format!("{lead}---\n{}\n---\n{after}", body.join("\n"))
            }
        }
    };
    let newline = if text.ends_with('\n') { "" } else { "\n" };
    format!("{text}{newline}{lines}\n")
}
