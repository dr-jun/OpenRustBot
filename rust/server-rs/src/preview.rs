//! Markdown as the one plain line a sidebar or a notification shows: `plainPreviewText`
//! (`shared/plain-preview.ts`) and `summarize` (`server/notify.ts`).
//!
//! The original is a chain of regular-expression replacements, and so is this: each pattern below is
//! the original's, in its order, written for an engine whose defaults differ from JavaScript's.
//!
//! - `^` and `$` under the `m` flag also stand beside U+2028 and U+2029, and `.` stops at them
//!   ([`BOL`], [`EOL`], [`DOT`]). Carriage returns are gone before any of them runs.
//! - `\s` is ECMAScript's white space ([`WS`]): U+FEFF is in it and U+0085 is not.
//! - `\b`, `\d` and the `i` flag are ASCII there (no `u` flag): written out here.
//!
//! `tests/data/preview-cases.json` holds what the original returns for 149 inputs
//! (`scripts/record-preview.mjs`); the tests compare every one.

use std::sync::OnceLock;

use fancy_regex::{Captures, Regex};
use unicode_segmentation::UnicodeSegmentation;

use crate::js::{WS, utf16_len};

/// `^` under the `m` flag (patterns that use it set `(?m)`).
const BOL: &str = r"(?:^|(?<=[\x{2028}\x{2029}]))";
/// `$` under the `m` flag.
const EOL: &str = r"(?:$|(?=[\x{2028}\x{2029}]))";
/// `.` without the `s` flag.
const DOT: &str = r"[^\n\x{2028}\x{2029}]";

fn is_js_space(c: char) -> bool {
    openmausbot_storage::js::is_js_whitespace(c)
}

fn compile(pattern: &str) -> Regex {
    // INFALLIBLE: every pattern is a constant, compiled by the tests below.
    Regex::new(pattern).expect("constant preview pattern")
}

/// A word spelled in either case, letter by letter: the `i` flag for an ASCII word.
fn either_case(word: &str) -> String {
    word.chars()
        .map(|c| {
            if c.is_ascii_alphabetic() {
                format!("[{}{}]", c.to_ascii_uppercase(), c.to_ascii_lowercase())
            } else {
                regex::escape(&c.to_string())
            }
        })
        .collect()
}

struct Patterns {
    escape: Regex,
    fence: Regex,
    code: Regex,
    image: Regex,
    image_ref: Regex,
    link: Regex,
    link_ref: Regex,
    definition: Regex,
    autolink: Regex,
    line_break: Regex,
    tag: Regex,
    heading: Regex,
    empty_heading: Regex,
    quote: Regex,
    rule: Regex,
    underline: Regex,
    list: Regex,
    table_rule: Regex,
    table_row: Regex,
    stars: Regex,
    underscores: Regex,
    strike: Regex,
    leftovers: Regex,
    parked_code: Regex,
    parked_escape: Regex,
    summary_fence: Regex,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let nws = format!("[^{WS}]");
        let tags = [
            "b", "strong", "i", "em", "u", "s", "del", "ins", "mark", "code", "kbd", "sub", "sup",
            "small", "span", "p", "div",
        ]
        .map(either_case)
        .join("|");
        Patterns {
            escape: compile(r"\\([\\`*_{}\[\]()#+\-.!|>~])"),
            // A closing fence is the same character, at least as long as the opening.
            fence: compile(&format!(
                r"(?m){BOL}[ \t]*((`|~)\2{{2,}})[^\n]*(?:\n([\s\S]*?))?(?:\n[ \t]*\1\2*[ \t]*(?=\n|\z)|\z)"
            )),
            code: compile(r"(`+)([^`]*?)\1"),
            image: compile(r"!\[([^\]]*)\]\((?:[^()]|\([^)]*\))*\)"),
            image_ref: compile(r"!\[([^\]]*)\]\[[^\]]*\]"),
            link: compile(r"\[([^\]]+)\]\((?:[^()]|\([^)]*\))*\)"),
            link_ref: compile(r"\[([^\]]+)\]\[[^\]]*\]"),
            definition: compile(&format!(
                r"(?m){BOL}[ \t]{{0,3}}\[[^\]]+\]:[ \t]+{nws}+{DOT}*{EOL}"
            )),
            autolink: compile(&format!(
                r"<((?:{}{}?|{}):[^>{WS}]+)>",
                either_case("http"),
                either_case("s"),
                either_case("mailto")
            )),
            line_break: compile(&format!(r"<{}[{WS}]*/?>", either_case("br"))),
            tag: compile(&format!(r"</?(?:{tags})(?![A-Za-z0-9_])[^>]*>")),
            heading: compile(&format!(r"(?m){BOL}[ \t]{{0,3}}#{{1,6}}[ \t]+")),
            empty_heading: compile(&format!(r"(?m){BOL}[ \t]{{0,3}}#{{1,6}}[ \t]*{EOL}")),
            quote: compile(&format!(r"(?m){BOL}[ \t]*(?:>[ \t]?)+")),
            // Before a list marker can eat its first dash: `- - -` is one rule.
            rule: compile(&format!(r"(?m){BOL}[ \t]{{0,3}}(?:[-*_][ \t]*){{3,}}{EOL}")),
            // A Setext heading's underline is no word of the line.
            underline: compile(&format!(r"(?m){BOL}[ \t]{{0,3}}(?:=+|-+)[ \t]*{EOL}")),
            list: compile(&format!(
                r"(?m){BOL}[ \t]*(?:[-*+]|[0-9]{{1,9}}[.)])[ \t]+(?:\[[ xX]\][ \t]+)?"
            )),
            table_rule: compile(&format!(
                r"(?m){BOL}[ \t]*\|?[ \t]*:?-{{3,}}:?[ \t]*(?:\|[ \t]*:?-{{3,}}:?[ \t]*)*\|?[ \t]*{EOL}"
            )),
            table_row: compile(&format!(r"(?m){BOL}[ \t]*\|({DOT}*)\|[ \t]*{EOL}")),
            // Underscores inside a word (snake_case) and a lone * (2 * 3) are not emphasis.
            stars: compile(&format!(r"(\*{{1,3}})(?={nws})([\s\S]*?{nws})\1")),
            underscores: compile(&format!(
                r"(_{{1,3}})(?={nws})([\s\S]*?{nws})\1(?![\p{{L}}\p{{N}}])"
            )),
            strike: compile(&format!(r"~~(?={nws})([\s\S]*?{nws})~~")),
            leftovers: compile(r"\*\*+|`{3,}|~~"),
            parked_code: compile(r"\x{E002}([0-9]+)\x{E003}"),
            parked_escape: compile(r"\x{E000}([0-9]+)\x{E001}"),
            summary_fence: compile(r"```[\s\S]*?```"),
        }
    })
}

fn group<'a>(caps: &'a Captures<'_>, index: usize) -> &'a str {
    caps.get(index).map_or("", |found| found.as_str())
}

fn replace(text: &str, pattern: &Regex, with: impl Fn(&Captures<'_>) -> String) -> String {
    pattern
        .replace_all(text, |caps: &Captures<'_>| with(caps))
        .into_owned()
}

/// A parked piece by its number, or nothing for a number no piece has.
fn parked<'a>(pieces: &'a [String], index: &str) -> &'a str {
    index
        .parse::<usize>()
        .ok()
        .and_then(|index| pieces.get(index))
        .map_or("", String::as_str)
}

/// `text.replace(/\s+/g, " ").trim()`.
fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        if is_js_space(c) {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out.trim_matches(is_js_space).to_owned()
}

/// `plainPreviewText`.
pub fn plain_preview_text(text: &str) -> String {
    let p = patterns();
    let unix = text.replace("\r\n", "\n").replace('\r', "\n");
    // A character escaped with a backslash is itself, and is put back at the end.
    let escaped = std::cell::RefCell::new(Vec::<String>::new());
    let mut out = replace(&unix, &p.escape, |caps| {
        let mut escaped = escaped.borrow_mut();
        escaped.push(group(caps, 1).to_owned());
        format!("\u{E000}{}\u{E001}", escaped.len() - 1)
    });
    let escaped = escaped.into_inner();
    // Code is kept as written: inside it an escape keeps its backslash.
    let code = std::cell::RefCell::new(Vec::<String>::new());
    let park = |body: &str| {
        let kept = replace(body, &p.parked_escape, |caps| {
            format!("\\{}", parked(&escaped, group(caps, 1)))
        });
        let mut code = code.borrow_mut();
        code.push(kept);
        format!("\u{E002}{}\u{E003}", code.len() - 1)
    };
    out = replace(&out, &p.fence, |caps| {
        format!("\n{}\n", park(group(caps, 3)))
    });
    out = replace(&out, &p.code, |caps| park(group(caps, 2)));
    let first = |caps: &Captures<'_>| group(caps, 1).to_owned();
    for pattern in [&p.image, &p.image_ref, &p.link, &p.link_ref] {
        out = replace(&out, pattern, first);
    }
    out = replace(&out, &p.definition, |_| String::new());
    out = replace(&out, &p.autolink, first);
    out = replace(&out, &p.line_break, |_| " ".to_owned());
    for pattern in [
        &p.tag,
        &p.heading,
        &p.empty_heading,
        &p.quote,
        &p.rule,
        &p.underline,
        &p.list,
        &p.table_rule,
    ] {
        out = replace(&out, pattern, |_| String::new());
    }
    out = replace(&out, &p.table_row, |caps| {
        group(caps, 1)
            .split('|')
            .map(|cell| cell.trim_matches(is_js_space))
            .filter(|cell| !cell.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    });
    let inner = |caps: &Captures<'_>| group(caps, 2).to_owned();
    out = replace(&out, &p.stars, inner);
    out = {
        let whole = out.as_str();
        replace(whole, &p.underscores, |caps| {
            let found = caps.get(0);
            let start = found.map_or(0, |found| found.start());
            // An underscore that follows a letter or a digit is part of a word.
            if whole[..start]
                .chars()
                .next_back()
                .is_some_and(is_letter_or_number)
            {
                return found.map_or("", |found| found.as_str()).to_owned();
            }
            group(caps, 2).to_owned()
        })
    };
    out = replace(&out, &p.strike, first);
    out = replace(&out, &p.leftovers, |_| String::new());
    let code = code.into_inner();
    out = replace(&out, &p.parked_code, |caps| {
        parked(&code, group(caps, 1)).to_owned()
    });
    out = replace(&out, &p.parked_escape, |caps| {
        parked(&escaped, group(caps, 1)).to_owned()
    });
    one_line(&out)
}

/// `[\p{L}\p{N}]`.
fn is_letter_or_number(c: char) -> bool {
    static LETTER_OR_NUMBER: OnceLock<regex::Regex> = OnceLock::new();
    // INFALLIBLE: constant pattern.
    let pattern = LETTER_OR_NUMBER
        .get_or_init(|| regex::Regex::new(r"^[\p{L}\p{N}]$").expect("letter or number"));
    let mut buffer = [0u8; 4];
    pattern.is_match(c.encode_utf8(&mut buffer))
}

/// `summarize`: fenced code stays out of a banner, the rest of the Markdown becomes one readable line,
/// cut at `max` UTF-16 units on a whole character as a reader sees one.
pub fn summarize(text: &str, max: usize) -> String {
    let line = plain_preview_text(&replace(text, &patterns().summary_fence, |_| {
        " ".to_owned()
    }));
    if utf16_len(&line) <= max {
        return line;
    }
    let cutoff = max.saturating_sub(1);
    // The start of the grapheme that holds the cut-off unit.
    let mut units = 0;
    let mut boundary = line.len();
    for (at, grapheme) in line.grapheme_indices(true) {
        let end = units + utf16_len(grapheme);
        if cutoff < end {
            boundary = at;
            break;
        }
        units = end;
    }
    format!("{}…", line[..boundary].trim_end_matches(is_js_space))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[input, plainPreviewText(input), summarize(input), summarize(input, 20)]`, recorded from the
    /// original by `scripts/record-preview.mjs`.
    #[test]
    fn matches_the_original_on_every_recorded_case() {
        let cases: Vec<(String, String, String, String)> =
            serde_json::from_str(include_str!("../tests/data/preview-cases.json"))
                .expect("recorded cases");
        assert!(cases.len() >= 140);
        let mut wrong = Vec::new();
        for (input, plain, banner, short) in &cases {
            let got = (
                plain_preview_text(input),
                summarize(input, 140),
                summarize(input, 20),
            );
            if (&got.0, &got.1, &got.2) != (plain, banner, short) {
                wrong.push(format!(
                    "input: {input:?}\n  plain:  {:?}\n  wanted: {plain:?}\n  banner: {:?}\n  wanted: {banner:?}\n  short:  {:?}\n  wanted: {short:?}",
                    got.0, got.1, got.2
                ));
            }
        }
        assert!(
            wrong.is_empty(),
            "{} of {} cases differ:\n{}",
            wrong.len(),
            cases.len(),
            wrong.join("\n")
        );
    }
}
