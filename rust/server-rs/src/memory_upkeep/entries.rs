//! The grammar of a dated memory entry and what makes two facts the same
//! (`server/memory-entries.ts`).
//!
//! `- YYYY-MM-DD · from <source> · text[ · until YYYY-MM-DD]`, struck through (`~~text~~`) when
//! superseded, with continuation lines that are indented or inside a code fence. An undated line is
//! not an entry and upkeep never touches it.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use super::text::{collapse_ws, is_letter_or_number, strip_bullet};
use crate::js::trim;

/// `MemoryEntryLine` (`server/memory-entries.ts:15-24`). `line` and `end` index the text split on
/// `\n`; `raw` is the first line without a trailing `\r`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryEntryLine {
    pub line: usize,
    pub end: usize,
    pub raw: String,
    pub prefix: String,
    pub body: String,
    pub date: String,
    pub until: Option<String>,
    pub struck: bool,
}

/// `DATED`: JavaScript's `\d` is ASCII only and its `.` stops at `\r`, U+2028 and U+2029 too.
fn dated() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(- ([0-9]{4}-[0-9]{2}-[0-9]{2}) · (?:from [^·\n]* · )?)([^\n\r\u{2028}\u{2029}]*)$",
        )
        .expect("dated regex")
    })
}

fn toggles_fence(line: &str) -> bool {
    line.matches("```").count() % 2 == 1
}

/// `alwaysCore` (`server/memory-entries.ts:11-13`): a safety or health fact always loads.
pub fn always_core(body: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i-u)\b(?:allerg\w*|anaphyla\w*|intoleran\w*|vegetarian|vegan|halal|kosher|gluten|lactose|diet\w*|diabet\w*|asthma\w*|epilep\w*|pregnan\w*|medicat\w*|medicine|medical|disabilit\w*|wheelchair|blind|deaf|health)\b")
            .expect("always core regex")
    });
    re.is_match(body)
}

/// `isMemoryDate` (`server/memory-entries.ts:26-30`): `YYYY-MM-DD` in ASCII digits naming a real day.
pub fn is_memory_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let number = |range: std::ops::Range<usize>| -> Option<u32> {
        let digits = &bytes[range];
        digits.iter().all(u8::is_ascii_digit).then(|| {
            digits
                .iter()
                .fold(0u32, |n, d| n * 10 + u32::from(d - b'0'))
        })
    };
    let (Some(year), Some(month), Some(day)) = (number(0..4), number(5..7), number(8..10)) else {
        return false;
    };
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&day)
}

/// `untilMark` (`server/memory-entries.ts:32-34`).
pub fn until_mark(until: Option<&str>) -> String {
    match until {
        Some(until) if !until.is_empty() => format!(" · until {until}"),
        _ => String::new(),
    }
}

/// `parseMemoryEntries` (`server/memory-entries.ts:39-64`).
pub fn parse_memory_entries(text: &str) -> Vec<MemoryEntryLine> {
    static UNTIL: OnceLock<Regex> = OnceLock::new();
    static TRAILING: OnceLock<Regex> = OnceLock::new();
    let until_re = UNTIL.get_or_init(|| {
        Regex::new(r" · until ([0-9]{4}-[0-9]{2}-[0-9]{2})(?: · |$)").expect("until regex")
    });
    let trailing_re = TRAILING.get_or_init(|| {
        Regex::new(r"(?: · (?:updated|confirmed|until|expired|superseded|moved) [0-9]{4}-[0-9]{2}-[0-9]{2})+$")
            .expect("trailing marks regex")
    });
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut out = Vec::new();
    let mut line = 0usize;
    while line < lines.len() {
        let raw = lines[line];
        let Some(caps) = dated().captures(raw) else {
            line += 1;
            continue;
        };
        let mut open = toggles_fence(raw);
        let mut end = line + 1;
        let mut next = line + 1;
        while next < lines.len() && !dated().is_match(lines[next]) {
            if !open
                && !lines[next].starts_with(' ')
                && !lines[next].starts_with('\t')
                && !lines[next].starts_with("```")
            {
                break;
            }
            if toggles_fence(lines[next]) {
                open = !open;
            }
            if !open {
                end = next + 1;
            }
            next += 1;
        }
        let rest = &caps[3];
        let struck = rest.starts_with("~~");
        let until = until_re.captures(rest).map(|c| c[1].to_owned());
        let unmarked = trailing_re.replace(rest, "");
        let unstruck = unmarked.strip_prefix("~~").unwrap_or(&unmarked);
        let unstruck = unstruck.strip_suffix("~~").unwrap_or(unstruck);
        out.push(MemoryEntryLine {
            line,
            end,
            raw: raw.to_owned(),
            prefix: caps[1].to_owned(),
            body: trim(unstruck).to_owned(),
            date: caps[2].to_owned(),
            until,
            struck,
        });
        line = end;
    }
    out
}

/// `isExpired` (`server/memory-entries.ts:66-68`): past its last day, compared as text.
pub fn is_expired(entry: &MemoryEntryLine, today: &str) -> bool {
    !entry.struck && entry.until.as_deref().is_some_and(|until| until < today)
}

/// `factIdentity` (`server/memory-entries.ts:79-87`). Deliberately narrow: `-10` and `10`, `C++`
/// and `C`, `API_KEY` and `api_key` stay different facts.
pub fn fact_identity(text: &str) -> String {
    let normalized: String = text.nfc().collect();
    let collapsed = collapse_ws(strip_bullet(&normalized));
    let trimmed = trim(&collapsed);
    trim(trimmed.strip_suffix('.').unwrap_or(trimmed)).to_owned()
}

/// `lineFactIdentity` (`server/memory-entries.ts:89-93`).
pub fn line_fact_identity(line: &str) -> String {
    if let Some(entry) = parse_memory_entries(line).into_iter().next() {
        return if entry.struck {
            String::new()
        } else {
            fact_identity(&entry.body)
        };
    }
    fact_identity(&line.replace("~~", ""))
}

/// `notebookIdentities` (`server/memory-entries.ts:95-97`), in the order a `Set` keeps them.
pub fn notebook_identities(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in text.split('\n') {
        let identity = line_fact_identity(line);
        if !identity.is_empty() && seen.insert(identity.clone()) {
            out.push(identity);
        }
    }
    out
}

/// `foldForMatch` (`server/memory-entries.ts:108-110`): case, width, curly quotes and spacing aside.
pub fn fold_for_match(text: &str) -> String {
    let lowered = text.nfkc().collect::<String>().to_lowercase();
    let quoted: String = lowered
        .chars()
        .map(|c| match c {
            '‘' | '’' | 'ʼ' => '\'',
            '“' | '”' => '"',
            other => other,
        })
        .collect();
    trim(&collapse_ws(&quoted)).to_owned()
}

/// `passageMatcher` (`server/memory-entries.ts:113-118`): whether a note mentions the passage as
/// whole words ("IST" is not in "dentist"). `None` for a passage too short to name anything.
pub struct PassageMatcher {
    folded: String,
}

pub fn passage_matcher(passage: &str) -> Option<PassageMatcher> {
    let folded = fold_for_match(passage);
    (folded.chars().filter(|c| is_letter_or_number(*c)).count() >= 3)
        .then_some(PassageMatcher { folded })
}

impl PassageMatcher {
    /// `pattern.test(foldForMatch(text))` with
    /// `(?<![\p{L}\p{N}])<passage>(?![\p{L}\p{N}])`.
    pub fn matches(&self, text: &str) -> bool {
        let text = fold_for_match(text);
        let mut from = 0usize;
        while let Some(found) = text[from..].find(&self.folded) {
            let start = from + found;
            let end = start + self.folded.len();
            let before = text[..start].chars().next_back();
            let after = text[end..].chars().next();
            if !before.is_some_and(is_letter_or_number) && !after.is_some_and(is_letter_or_number) {
                return true;
            }
            from = start + text[start..].chars().next().map_or(1, char::len_utf8);
        }
        false
    }
}
