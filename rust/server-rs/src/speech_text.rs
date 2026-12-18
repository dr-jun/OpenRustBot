//! What a voice reads of a reply (`server/tts/speech-text.ts`, feature F28): `speakable` turns
//! Markdown into plain sentences and `toUtterances` cuts them into the blocks a voice speaks one by
//! one. `scripts/record-speech-text.mjs` records what the original answers for a set of texts
//! (`tests/data/speech-text-cases.json`); the tests below replay every one.
//!
//! Every expression is the original's, run with JavaScript's `\s`, `\b` and `.` ([`crate::js_text`]).
//! The original's `m` flag is written out: `^` as "after a line end or at the start" and `$` as
//! "before a line end or at the end", with JavaScript's four line ends. Emphasis is found on the
//! CommonMark tree, as `fromMarkdown` finds it ([`crate::message_file::commonmark_tree`]). Lengths and
//! cuts count UTF-16 units, as the original's do.
//!
//! Not ported (refused): a block with no space to cut at, which the original cuts at a word or a
//! grapheme as `Intl.Segmenter` finds them (`unspacedCut`), and a text markdown-rs cannot read.

use crate::js::{trim, utf16_len};
use crate::js_text::{Found, Pattern, pattern};

/// `VOICE_FIRST_BLOCK_MAX_CHARS`.
pub const VOICE_FIRST_BLOCK_MAX_CHARS: usize = 90;
const MIN_CHARS: usize = 12;
const MAX_CHARS: usize = 320;

// `^` and `$` under the `m` flag.
macro_rules! line_start {
    () => {
        "(?<![^\\n\\r\u{2028}\u{2029}])"
    };
}
macro_rules! line_end {
    () => {
        "(?![^\\n\\r\u{2028}\u{2029}])"
    };
}

pattern!(backtick_fence, r"```([^\n]*)\n[\s\S]*?(?:```|$)", false);
pattern!(tilde_fence, r"~~~([^\n]*)\n[\s\S]*?(?:~~~|$)", false);
pattern!(image, r"!\[([^\]]*)\]\([^)]*\)", false);
pattern!(link, r"\[([^\]]+)\]\([^)]*\)", false);
pattern!(angle_link, r"<https?:\/\/[^>\s]+>", false);
pattern!(bare_link, r"\bhttps?:\/\/\S+", false);
pattern!(
    table_rule,
    concat!(line_start!(), r"\s*\|?[\s:-]*\|[\s|:-]*", line_end!()),
    false
);
pattern!(
    table_row,
    concat!(line_start!(), r"\s*\|(.+)\|\s*", line_end!()),
    false
);
pattern!(inline_code, r"`([^`\n]+)`", false);
pattern!(
    heading,
    concat!(line_start!(), r"\s{0,3}#{1,6}\s+(.*)", line_end!()),
    false
);
pattern!(ends_sentence, r"[.!?:;]\s*$", false);
pattern!(bullet, concat!(line_start!(), r"\s*[-*+]\s+"), false);
pattern!(numbered, concat!(line_start!(), r"\s*\d+[.)]\s+"), false);
pattern!(quote, concat!(line_start!(), r"\s*>\s?"), false);
pattern!(
    rule,
    concat!(line_start!(), r"\s*(?:[-*_]\s*){3,}", line_end!()),
    false
);
pattern!(strike, r"~~(.*?)~~", false);
pattern!(task_box, r"\[[ xX]\]\s*", false);
pattern!(path, r"(?:[\w.@-]+\/){1,}([\w.-]+\.\w{1,6})\b", false);
pattern!(blank_lines, r"\n{2,}", false);
pattern!(new_line, r"\n", false);
pattern!(spaces, r"\s+", false);
pattern!(space_before_mark, r"\s+([.,!?;:])", false);
pattern!(stops, r"(?:\.\s*){2,}", false);
pattern!(comma_stop, r",\s*\.", false);

fn emoji() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // INFALLIBLE: a constant pattern the tests build.
    RE.get_or_init(|| {
        regex::Regex::new(
            r"[\x{1F000}-\x{1FAFF}\x{2600}-\x{27BF}\x{FE00}-\x{FE0F}\x{2190}-\x{21FF}\x{2B00}-\x{2BFF}]",
        )
        .unwrap_or_else(|error| panic!("emoji pattern: {error}"))
    })
}

fn letter_or_number() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // INFALLIBLE: a constant pattern the tests build.
    RE.get_or_init(|| {
        regex::Regex::new(r"[\p{L}\p{N}]").unwrap_or_else(|error| panic!("letters: {error}"))
    })
}

/// `text.replace(re, with)` of a global expression. None of these expressions matches nothing.
fn replace_all(re: &Pattern, text: &str, mut with: impl FnMut(&Found<'_>) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    while let Some(found) = re.find_from(text, last) {
        if found.end() == found.start() {
            break;
        }
        out.push_str(&text[last..found.start()]);
        out.push_str(&with(&found));
        last = found.end();
    }
    out.push_str(&text[last..]);
    out
}

/// `text.replace(re, "...")` with `$1` standing for the first group.
fn replace_with(re: &Pattern, text: &str, replacement: &str) -> String {
    replace_all(re, text, |found| {
        replacement.replace("$1", found.get(1).unwrap_or(""))
    })
}

/// `stripEmphasis(text)`: the markers of every emphasis and strong emphasis taken out.
fn strip_emphasis(text: &str) -> Result<String, String> {
    use markdown::mdast::Node;
    // micromark reads a character outside the Basic Multilingual Plane as two UTF-16 units, neither of
    // them punctuation or space, so an emoji next to `*` or `_` is read as a letter would be. Each is
    // given to markdown-rs as two letters of its four bytes, which it reads the same way.
    let masked: std::borrow::Cow<'_, str> = if text.chars().any(|c| c.len_utf16() == 2) {
        text.chars()
            .map(|c| {
                if c.len_utf16() == 2 {
                    "\u{1c2}\u{1c2}".to_owned()
                } else {
                    c.to_string()
                }
            })
            .collect::<String>()
            .into()
    } else {
        text.into()
    };
    let (tree, origin) = crate::message_file::commonmark_tree(&masked)
        .ok_or_else(|| "a reply that markdown-rs cannot read".to_owned())?;
    let at = |offset: usize| origin.get(offset).copied().unwrap_or(text.len());
    let mut markers: Vec<(usize, usize)> = Vec::new();
    let mut pending = vec![&tree];
    while let Some(node) = pending.pop() {
        if let Some(children) = node.children() {
            pending.extend(children.iter());
        }
        let width = match node {
            Node::Emphasis(_) => 1,
            Node::Strong(_) => 2,
            _ => continue,
        };
        let Some(position) = node.position() else {
            continue;
        };
        let (start, end) = (at(position.start.offset), at(position.end.offset));
        markers.push((start, start + width));
        markers.push((end.saturating_sub(width), end));
    }
    markers.sort_by_key(|marker| marker.0);
    let slice = |from: usize, to: usize| -> &str {
        if from >= to {
            ""
        } else {
            text.get(from..to.min(text.len())).unwrap_or("")
        }
    };
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end) in markers {
        out.push_str(slice(cursor, start));
        cursor = end;
    }
    out.push_str(slice(cursor, text.len()));
    Ok(out)
}

/// `describeCodeBlock(fence)`.
fn describe_code_block(fence: &str) -> String {
    let first = trim(fence).split(crate::js::is_ws).next().unwrap_or("");
    let lang: String = first
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '#')
        .collect::<String>()
        .to_lowercase();
    let name = match lang.as_str() {
        "ts" | "tsx" => "TypeScript",
        "js" | "jsx" => "JavaScript",
        "py" => "Python",
        "sh" | "bash" | "zsh" => "shell",
        "json" => "JSON",
        "yml" | "yaml" => "YAML",
        "sql" => "SQL",
        "rs" => "Rust",
        "go" => "Go",
        "swift" => "Swift",
        "diff" => "diff",
        // A plain object's own `constructor`, which the lookup finds.
        "constructor" => "function Object() { [native code] }",
        _ => return ". (a code block) ".to_owned(),
    };
    format!(". (a {name} code block) ")
}

/// `shortenPaths(text)`.
fn shorten_paths(text: &str) -> String {
    replace_with(path(), text, "$1")
}

/// `speakable(input)` (`server/tts/speech-text.ts:59-123`).
pub fn speakable(input: &str) -> Result<String, String> {
    if input.is_empty() {
        return Ok(String::new());
    }
    let fence = |found: &Found<'_>| describe_code_block(found.get(1).unwrap_or(""));
    let mut text = replace_all(backtick_fence(), input, fence);
    text = replace_all(tilde_fence(), &text, fence);
    text = strip_emphasis(&text)?;
    let mut failed: Option<String> = None;
    text = replace_all(image(), &text, |found| {
        match strip_emphasis(found.get(1).unwrap_or("")) {
            Ok(description) if !description.is_empty() => format!(". (image: {description}) "),
            Ok(_) => ". (an image) ".to_owned(),
            Err(error) => {
                failed.get_or_insert(error);
                String::new()
            }
        }
    });
    if let Some(error) = failed {
        return Err(error);
    }
    text = replace_with(link(), &text, "$1");
    text = replace_with(angle_link(), &text, " a link ");
    text = replace_with(bare_link(), &text, " a link ");

    text = replace_with(table_rule(), &text, "");
    text = replace_all(table_row(), &text, |found| {
        found
            .get(1)
            .unwrap_or("")
            .split('|')
            .map(trim)
            .filter(|cell| !cell.is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    });

    text = replace_all(inline_code(), &text, |found| {
        let code = found.get(1).unwrap_or("");
        if utf16_len(code) <= 40 {
            code.to_owned()
        } else {
            " that snippet ".to_owned()
        }
    });

    text = replace_all(heading(), &text, |found| {
        let head = found.get(1).unwrap_or("");
        if ends_sentence().test(head) {
            head.to_owned()
        } else {
            format!("{}.", trim(head))
        }
    });

    text = replace_with(bullet(), &text, "");
    text = replace_with(numbered(), &text, "");
    text = replace_with(quote(), &text, "");
    text = replace_with(rule(), &text, "");

    text = replace_with(strike(), &text, "$1");
    text = replace_with(task_box(), &text, "");
    text = shorten_paths(&text);
    text = emoji().replace_all(&text, "").into_owned();

    text = replace_with(blank_lines(), &text, ". ");
    text = replace_with(new_line(), &text, ". ");

    text = replace_with(spaces(), &text, " ");
    text = replace_with(space_before_mark(), &text, "$1");
    text = replace_with(stops(), &text, ". ");
    text = replace_with(comma_stop(), &text, ".");
    let text = trim(&text);

    Ok(if letter_or_number().is_match(text) {
        text.to_owned()
    } else {
        String::new()
    })
}

/// Whether a UTF-16 unit is a `\w` of the original's (ASCII).
fn word_unit(unit: u16) -> bool {
    unit < 0x80 && {
        let b = unit as u8;
        b.is_ascii_alphanumeric() || b == b'_'
    }
}

/// `text.replace(BOUNDARY, "$1$2\u0000")` (`server/tts/speech-text.ts:130`): a sentence's end mark,
/// what closes after it, and the space that follows become the mark, the closers and a cut.
fn mark_boundaries(text: &[u16]) -> Vec<u16> {
    const ABBREVIATIONS: &[&str] = &[
        "e.g", "i.e", "etc", "vs", "Dr", "Mr", "Mrs", "Ms", "No", "approx",
    ];
    let is_ws = |unit: u16| char::from_u32(u32::from(unit)).is_some_and(crate::js::is_ws);
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let unit = text[i];
        let is_mark = matches!(unit, 0x2e | 0x21 | 0x3f);
        let after_abbreviation = || {
            ABBREVIATIONS.iter().any(|word| {
                let word: Vec<u16> = word.encode_utf16().collect();
                i >= word.len()
                    && text[i - word.len()..i] == word[..]
                    && (i == word.len() || !word_unit(text[i - word.len() - 1]))
            })
        };
        let after_stop_or_digit =
            || i > 0 && (text[i - 1] == 0x2e || (0x30..=0x39).contains(&text[i - 1]));
        if is_mark && !after_abbreviation() && !after_stop_or_digit() {
            let mut close = i + 1;
            while close < text.len() && matches!(text[close], 0x22 | 0x27 | 0x29 | 0x5d) {
                close += 1;
            }
            let mut end = close;
            while end < text.len() && is_ws(text[end]) {
                end += 1;
            }
            if end > close {
                out.extend_from_slice(&text[i..close]);
                out.push(0);
                i = end;
                continue;
            }
        }
        out.push(unit);
        i += 1;
    }
    out
}

/// `trim()` of a run of UTF-16 units.
fn trim_units(units: &[u16]) -> &[u16] {
    let is_ws = |unit: &u16| char::from_u32(u32::from(*unit)).is_some_and(crate::js::is_ws);
    let start = units.iter().position(|u| !is_ws(u)).unwrap_or(units.len());
    let end = units
        .iter()
        .rposition(|u| !is_ws(u))
        .map_or(start, |end| end + 1);
    &units[start..end.max(start)]
}

/// `window.lastIndexOf(needle)`, or -1.
fn last_index_of(window: &[u16], needle: &str) -> isize {
    let needle: Vec<u16> = needle.encode_utf16().collect();
    if needle.len() > window.len() {
        return -1;
    }
    (0..=window.len() - needle.len())
        .rev()
        .find(|&at| window[at..at + needle.len()] == needle[..])
        .map_or(-1, |at| at as isize)
}

/// `splitLong(text, maxChars)` (`server/tts/speech-text.ts:177-194`).
fn split_long(text: &[u16], max_chars: usize) -> Result<Vec<Vec<u16>>, String> {
    let mut out = Vec::new();
    let mut rest: Vec<u16> = text.to_vec();
    while rest.len() > max_chars {
        let window = &rest[..max_chars];
        let at = last_index_of(window, ", ")
            .max(last_index_of(window, "; "))
            .max(last_index_of(window, " \u{2014} "));
        let cut = if 2 * at > max_chars as isize {
            at + 1
        } else {
            last_index_of(window, " ")
        };
        if cut <= 0 {
            return Err(
                "a block with no space to cut at, which the original cuts at a word as Intl.Segmenter finds it"
                    .to_owned(),
            );
        }
        let cut = cut as usize;
        out.push(trim_units(&rest[..cut]).to_vec());
        rest = trim_units(&rest[cut..]).to_vec();
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    Ok(out)
}

/// `toUtterances(input, { firstBlockMaxChars })` (`server/tts/speech-text.ts:134-175`).
pub fn to_utterances(input: &str, first_block_max: Option<usize>) -> Result<Vec<String>, String> {
    let text = speakable(input)?;
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let marked = mark_boundaries(&units);
    let mut out: Vec<Vec<u16>> = Vec::new();
    for piece in marked.split(|unit| *unit == 0) {
        let piece = trim_units(piece);
        if piece.is_empty() {
            continue;
        }
        let parts = if piece.len() <= MAX_CHARS {
            vec![piece.to_vec()]
        } else {
            split_long(piece, MAX_CHARS)?
        };
        for part in parts {
            match out.last_mut() {
                Some(prev)
                    if !prev.is_empty()
                        && prev.len() + part.len() < MAX_CHARS
                        && (prev.len() < MIN_CHARS || part.len() < MIN_CHARS) =>
                {
                    prev.push(0x20);
                    prev.extend_from_slice(&part);
                }
                _ => out.push(part),
            }
        }
    }
    if let (Some(max), Some(first)) = (first_block_max, out.first())
        && first.len() > max
    {
        let first = out.remove(0);
        let pieces = split_long(&first, max)?;
        out.splice(0..0, pieces);
    }
    Ok(out
        .into_iter()
        .map(|units| String::from_utf16_lossy(&units))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_are_spoken_as_the_original_speaks_them() {
        assert_eq!(
            to_utterances(
                "Hello **world**. This is a test of the system! And e.g. this. Okay?",
                Some(VOICE_FIRST_BLOCK_MAX_CHARS)
            ),
            Ok(vec![
                "Hello world.".to_owned(),
                "This is a test of the system!".to_owned(),
                "And e.g. this. Okay?".to_owned(),
            ])
        );
        assert_eq!(to_utterances("", None), Ok(Vec::new()));
        assert_eq!(to_utterances("...", None), Ok(Vec::new()));
        assert_eq!(
            speakable("```constructor\nx\n```"),
            Ok(". (a function Object() { [native code] } code block)".to_owned())
        );
    }

    /// Every text `scripts/record-speech-text.mjs` recorded, and what the original answered.
    #[test]
    fn recorded_cases_replay() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../tests/data/speech-text-cases.json"))
                .expect("recorded cases");
        let cases = cases["cases"].as_array().expect("cases");
        assert!(cases.len() > 50);
        for case in cases {
            let input = case["input"].as_str().expect("input");
            let first = case["firstBlockMaxChars"].as_u64().map(|n| n as usize);
            let got = to_utterances(input, first);
            match case.get("utterances") {
                Some(serde_json::Value::Array(want)) => {
                    let want: Vec<String> = want
                        .iter()
                        .map(|u| u.as_str().unwrap_or("").to_owned())
                        .collect();
                    if case["segmenter"].as_bool() == Some(true) {
                        assert!(got.is_err(), "{input:?} needs Intl.Segmenter: {got:?}");
                    } else {
                        assert_eq!(got.as_ref(), Ok(&want), "{input:?}");
                    }
                }
                _ => panic!("case without utterances: {case}"),
            }
            if let Some(serde_json::Value::String(want)) = case.get("speakable") {
                assert_eq!(speakable(input).as_ref(), Ok(want), "speakable {input:?}");
            }
        }
    }
}
