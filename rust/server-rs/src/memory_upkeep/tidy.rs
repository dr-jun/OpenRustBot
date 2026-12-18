//! The TIDY step without its model call (`server/memory-tidy.ts`): which entries are expired,
//! duplicated or contradicted, the question put to the model, the reading of its answer, and the
//! text that applying a plan leaves.

use std::collections::{HashMap, HashSet};

use super::entries::{MemoryEntryLine, fact_identity, is_expired, parse_memory_entries};
use super::json::{Js, object_payload};
use super::text::collapse_ws;
use crate::js::{slice_utf16, trim};

pub const CONTRADICTION_SHARE: f64 = 0.2;
pub const TIDY_MARKER: &str = "You are the TIDY step of a memory system";
const PROMPT_ENTRIES: usize = 200;

/// `Contradiction` (`server/memory-tidy.ts:7-12`): `a` and `b` index the candidates the prompt
/// numbered; `keep_a` is `keep === "a"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contradiction {
    pub a: usize,
    pub b: usize,
    pub keep_a: bool,
    pub remainder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superseded {
    pub loser: MemoryEntryLine,
    pub winner: MemoryEntryLine,
    pub remainder: Option<String>,
}

/// `TidyPlan` (`server/memory-tidy.ts:14-19`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TidyPlan {
    pub expired: Vec<MemoryEntryLine>,
    pub duplicates: Vec<MemoryEntryLine>,
    pub superseded: Vec<Superseded>,
    pub deferred: usize,
}

/// `duplicatesOf`: of entries with one identity, all but the newest (on one date, the lowest in
/// the file), group by group in the order each identity first appears.
fn duplicates_of(live: &[MemoryEntryLine]) -> Vec<MemoryEntryLine> {
    let mut order: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, Vec<&MemoryEntryLine>> = HashMap::new();
    for entry in live {
        let key = fact_identity(&entry.body);
        if key.is_empty() {
            continue;
        }
        if !by_key.contains_key(&key) {
            order.push(key.clone());
        }
        by_key.entry(key).or_default().push(entry);
    }
    let mut older = Vec::new();
    for key in order {
        let mut group = by_key.remove(&key).unwrap_or_default();
        if group.len() < 2 {
            continue;
        }
        group.sort_by(|x, y| y.date.cmp(&x.date).then(y.line.cmp(&x.line)));
        older.extend(group.into_iter().skip(1).cloned());
    }
    older
}

fn live_entries(text: &str, today: &str) -> Vec<MemoryEntryLine> {
    parse_memory_entries(text)
        .into_iter()
        .filter(|e| !e.struck && !is_expired(e, today))
        .collect()
}

/// `contradictionCandidates` (`server/memory-tidy.ts:37-41`): the live entries, less duplicates.
pub fn contradiction_candidates(text: &str, today: &str) -> Vec<MemoryEntryLine> {
    let live = live_entries(text, today);
    let dupes: HashSet<usize> = duplicates_of(&live).iter().map(|e| e.line).collect();
    live.into_iter()
        .filter(|e| !dupes.contains(&e.line))
        .collect()
}

/// `contradictionBudget` (`server/memory-tidy.ts:43-45`).
pub fn contradiction_budget(live_entries: usize) -> usize {
    (live_entries as f64 * CONTRADICTION_SHARE).floor() as usize
}

/// `planTidy` (`server/memory-tidy.ts:47-72`).
pub fn plan_tidy(
    text: &str,
    today: &str,
    contradictions: &[Contradiction],
    minimum_budget: usize,
) -> TidyPlan {
    let entries = parse_memory_entries(text);
    let expired: Vec<MemoryEntryLine> = entries
        .iter()
        .filter(|e| is_expired(e, today))
        .cloned()
        .collect();
    let live = live_entries(text, today);
    let duplicates = duplicates_of(&live);
    let candidates = contradiction_candidates(text, today);
    let budget = minimum_budget.max(contradiction_budget(live.len()));
    let mut touched: HashSet<usize> = HashSet::new();
    let mut superseded = Vec::new();
    let mut deferred = 0usize;
    for pair in contradictions {
        let (Some(a), Some(b)) = (candidates.get(pair.a), candidates.get(pair.b)) else {
            continue;
        };
        if a.line == b.line {
            continue;
        }
        let (winner, loser) = if pair.keep_a { (a, b) } else { (b, a) };
        if touched.contains(&winner.line) || touched.contains(&loser.line) {
            continue;
        }
        if superseded.len() >= budget {
            deferred += 1;
            continue;
        }
        superseded.push(Superseded {
            loser: loser.clone(),
            winner: winner.clone(),
            remainder: pair.remainder.clone().filter(|r| !r.is_empty()),
        });
        touched.insert(loser.line);
        touched.insert(winner.line);
    }
    TidyPlan {
        expired,
        duplicates,
        superseded,
        deferred,
    }
}

/// `planChanges` (`server/memory-tidy.ts:74-76`).
pub fn plan_changes(plan: &TidyPlan) -> usize {
    plan.expired.len() + plan.duplicates.len() + plan.superseded.len()
}

/// What `applyTidy` gives: the text left, and each expired entry as the archive takes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tidied {
    pub text: String,
    pub archived: Vec<String>,
}

/// `applyTidy` (`server/memory-tidy.ts:78-90`). A duplicate loses its first line only: lines that
/// continued it stay where they were, as in the original.
pub fn apply_tidy(text: &str, plan: &TidyPlan, today: &str) -> Tidied {
    let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    let mut drop: HashSet<usize> = plan.duplicates.iter().map(|e| e.line).collect();
    for entry in &plan.expired {
        drop.extend(entry.line..entry.end);
    }
    for Superseded {
        loser, remainder, ..
    } in &plan.superseded
    {
        let struck = format!("{}~~{}~~ · superseded {today}", loser.prefix, loser.body);
        lines[loser.line] = match remainder {
            Some(remainder) => format!("{struck}\n- {today} · from tidy-up · {remainder}"),
            None => struck,
        };
    }
    let archived = plan
        .expired
        .iter()
        .map(|e| {
            let mut block = vec![format!("{} · expired {today}", e.raw)];
            block.extend(lines[e.line + 1..e.end].iter().cloned());
            block.join("\n")
        })
        .collect();
    let kept: Vec<&str> = lines
        .iter()
        .enumerate()
        .filter(|(index, _)| !drop.contains(index))
        .map(|(_, line)| line.as_str())
        .collect();
    Tidied {
        text: kept.join("\n"),
        archived,
    }
}

/// `contradictionPrompt` (`server/memory-tidy.ts:92-107`): the request of the tidy model call.
pub fn contradiction_prompt(candidates: &[MemoryEntryLine]) -> String {
    let listed = candidates
        .iter()
        .take(PROMPT_ENTRIES)
        .enumerate()
        .map(|(index, e)| format!("[{index}] ({}) {}", e.date, e.body))
        .collect::<Vec<_>>()
        .join("\n");
    [
        format!("{TIDY_MARKER}. You have no tools. Read only the numbered notebook lines below, each with the date it was written.").as_str(),
        "",
        if listed.is_empty() {
            "(nothing)"
        } else {
            listed.as_str()
        },
        "",
        "Find pairs of lines that cannot both be true now: a direct contradiction about the same thing (a changed number, a new city, a reversed preference) — not a refinement, not two different topics, not two facts that can both hold.",
        "Numbers, signs and symbols matter: \"balance is -10\" and \"balance is 10\" contradict; \"uses C\" and \"uses C++\" may both be true.",
        "For each pair say which to keep: the later line unless the earlier one is clearly the correction.",
        "When the line that loses also states other facts that are still true, give them as remainder, one sentence, worded as in the line; otherwise omit remainder.",
        "Answer with one JSON object and nothing else:",
        "{\"pairs\": [{\"a\": <index>, \"b\": <index>, \"keep\": \"a\"|\"b\", \"remainder\": \"optional\"}]}",
        "An empty list {\"pairs\": []} is the normal answer. Never invent a contradiction.",
    ]
    .join("\n")
}

/// `parseContradictions` (`server/memory-tidy.ts:109-140`): the model's answer, validated against
/// the number of candidates it was shown. Anything malformed is dropped, never guessed.
pub fn parse_contradictions(text: &str, count: usize) -> Vec<Contradiction> {
    let Some(parsed) = object_payload(text) else {
        return Vec::new();
    };
    let Some(pairs) = parsed.get("pairs").and_then(Js::as_array) else {
        return Vec::new();
    };
    let limit = count.min(PROMPT_ENTRIES) as i64;
    let mut out = Vec::new();
    let mut seen: HashSet<(i64, i64)> = HashSet::new();
    for pair in pairs {
        if !pair.is_object_like() {
            continue;
        }
        // `a === b` compares the numbers, so two integers too large to index are told apart first.
        let (Some(a), Some(b)) = (pair.get("a"), pair.get("b")) else {
            continue;
        };
        if !a.is_integer() || !b.is_integer() || a.as_f64() == b.as_f64() {
            continue;
        }
        let (Some(ia), Some(ib)) = (a.as_integer(), b.as_integer()) else {
            continue;
        };
        if ia < 0 || ib < 0 || ia >= limit || ib >= limit {
            continue;
        }
        let keep_a = match pair.get("keep").and_then(Js::as_str) {
            Some("a") => true,
            Some("b") => false,
            _ => continue,
        };
        if !seen.insert((ia.min(ib), ia.max(ib))) {
            continue;
        }
        let rest = match pair.get("remainder").and_then(Js::as_str) {
            Some(remainder) => {
                let cleaned = collapse_ws(remainder).replace("~~", "");
                slice_utf16(trim(&cleaned), 0, 300)
            }
            None => String::new(),
        };
        out.push(Contradiction {
            a: ia as usize,
            b: ib as usize,
            keep_a,
            remainder: (!rest.is_empty()).then_some(rest),
        });
    }
    out
}
