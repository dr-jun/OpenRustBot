//! The ORGANIZE step without its model call (`server/memory-organize.ts`): which entries of
//! `MEMORY.md` may move to a topic file, the question put to the model, the reading of its answer,
//! and the split of the text a set of moves gives.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;

use super::capture::{clean_aliases, topic_file_name};
use super::entries::{
    MemoryEntryLine, always_core, fact_identity, is_expired, parse_memory_entries,
};
use super::json::{Js, object_payload};
use crate::js::trim;

pub const ORGANIZE_MARKER: &str = "You are the ORGANIZE step of a memory system";
pub const MAX_MOVES: usize = 20;
const PROMPT_ENTRIES: usize = 60;

/// `TopicMove` (`server/memory-organize.ts:8-12`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicMove {
    pub entry: MemoryEntryLine,
    pub topic: String,
    pub aliases: Vec<String>,
}

/// `PERSON_RULE`: a rule the person gave is never moved. Case is folded the way a JavaScript regex
/// without the `u` flag folds it (ASCII letters only).
fn person_rule(body: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^(?:(?i-u:always)|(?i-u:never)|(?i-u:don)(?:’|')?(?i-u:t)|(?i-u:do not)|(?i-u:from now on)|(?i-u:every time)|(?i-u:whenever))(?-u:\b)")
            .expect("person rule regex")
    });
    re.is_match(body)
}

/// `organizeCandidates` (`server/memory-organize.ts:16-20`). `core` holds the identities an
/// earlier call already judged core.
pub fn organize_candidates(
    text: &str,
    today: &str,
    core: &HashSet<String>,
) -> Vec<MemoryEntryLine> {
    parse_memory_entries(text)
        .into_iter()
        .filter(|e| {
            !e.struck
                && !is_expired(e, today)
                && !core.contains(&fact_identity(&e.body))
                && !always_core(&e.body)
                && !person_rule(trim(&e.body))
        })
        .take(PROMPT_ENTRIES)
        .collect()
}

/// `organizePrompt` (`server/memory-organize.ts:22-41`): the request of the organize model call.
pub fn organize_prompt(
    candidates: &[MemoryEntryLine],
    topics: &str,
    today: Option<&str>,
) -> String {
    let listed = candidates
        .iter()
        .enumerate()
        .map(|(index, e)| format!("[{index}] {} (noted {})", e.body, e.date))
        .collect::<Vec<_>>()
        .join("\n");
    let today_note = match today {
        Some(today) if !today.is_empty() => format!(" (today is {today})"),
        _ => String::new(),
    };
    let topics = trim(topics);
    [
        format!("{ORGANIZE_MARKER}. You have no tools. Read only what is below.").as_str(),
        "",
        format!("An assistant's core notebook, loaded into every conversation, holds these numbered lines{today_note}:").as_str(),
        if listed.is_empty() {
            "(nothing)"
        } else {
            listed.as_str()
        },
        "",
        format!("Topic files it already keeps:\n{}", if topics.is_empty() { "(none yet)" } else { topics }).as_str(),
        "",
        "Core, never moved: facts about the person themselves that matter in any conversation — their name, where they live now, their company and role, their diet, allergies and health needs, how they like to be spoken to, and standing decisions.",
        "Move a line only when it is detail about a particular subject: another person (\"asha\"), a project or client, a trip or a place, likes and dislikes in one domain (\"food\"). Reuse an existing topic name when one fits; otherwise name a new one in one or two words.",
        "Also move a work log that is finished or stale: a progress or status line about one task, ticket, pull request, release, deploy or errand that is done, merged, shipped or cancelled, or that was noted more than two weeks ago and has not changed since. File it under its project's topic when one fits, otherwise under \"work-log\".",
        "Never move a rule or preference the person gave (\"always…\", \"never…\", \"from now on…\"), even when it names a project.",
        "When in doubt, keep the line in the notebook.",
        "For each line to move, give its number, the topic, and aliases: two to five other words someone might use when asking about that subject.",
        "Answer with one JSON object and nothing else:",
        "{\"moves\": [{\"i\": <number>, \"topic\": \"name\", \"aliases\": [\"...\"]}]}",
        "When every line is core, answer {\"moves\": []}.",
    ]
    .join("\n")
}

/// `parseMoves` (`server/memory-organize.ts:43-76`): `None` when the answer is not a list of valid
/// moves (one bad move refuses the whole answer); a repeated line number is skipped.
pub fn parse_moves(text: &str, candidates: &[MemoryEntryLine]) -> Option<Vec<TopicMove>> {
    let parsed = object_payload(text)?;
    let moves = parsed.get("moves").and_then(Js::as_array)?;
    let mut out = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    for item in moves {
        if !item.is_object_like() {
            return None;
        }
        let index = item.get("i")?;
        if !index.is_integer() {
            return None;
        }
        let i = index.as_integer().filter(|i| *i >= 0)? as usize;
        if i >= candidates.len() {
            return None;
        }
        if seen.contains(&i) {
            continue;
        }
        let name = topic_file_name(item.get("topic").and_then(Js::as_str))?;
        seen.insert(i);
        out.push(TopicMove {
            entry: candidates[i].clone(),
            topic: name,
            aliases: item.get("aliases").map(clean_aliases).unwrap_or_default(),
        });
    }
    Some(out)
}

/// What one topic takes from a set of moves: each entry with its continuation lines, and the
/// aliases the moves named, each once.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TopicGroup {
    pub lines: Vec<String>,
    pub aliases: Vec<String>,
}

/// `applyMoves` (`server/memory-organize.ts:78-90`): the text without the moved entries, and the
/// topics in the order the moves first name them.
pub fn apply_moves(text: &str, moves: &[TopicMove]) -> (String, Vec<(String, TopicGroup)>) {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut drop: HashSet<usize> = HashSet::new();
    let mut by_topic: Vec<(String, TopicGroup)> = Vec::new();
    for mv in moves {
        drop.extend(mv.entry.line..mv.entry.end);
        let at = match by_topic.iter().position(|(topic, _)| *topic == mv.topic) {
            Some(at) => at,
            None => {
                by_topic.push((mv.topic.clone(), TopicGroup::default()));
                by_topic.len() - 1
            }
        };
        let group = &mut by_topic[at].1;
        let from = mv.entry.line.min(lines.len());
        let to = mv.entry.end.min(lines.len());
        group.lines.push(lines[from..to].join("\n"));
        for alias in &mv.aliases {
            if !group.aliases.contains(alias) {
                group.aliases.push(alias.clone());
            }
        }
    }
    let kept: Vec<&str> = lines
        .iter()
        .enumerate()
        .filter(|(index, _)| !drop.contains(index))
        .map(|(_, line)| *line)
        .collect();
    (kept.join("\n"), by_topic)
}
