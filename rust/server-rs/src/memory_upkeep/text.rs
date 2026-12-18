//! JavaScript text rules the original's memory code depends on: what `\s` and `trim()` take, the
//! bullet a fact may start with, and the order `localeCompare` gives file names.

use std::cmp::Ordering;
use std::sync::OnceLock;

use regex::Regex;

pub(crate) use crate::js::{WS, is_ws as is_js_space};

/// `text.replace(/\s+/g, " ")`.
pub(crate) fn collapse_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if is_js_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}

/// `text.replace(/^\s*(?:[-*•]|\d+[.)])\s+/, "")`: one leading bullet or list number.
pub(crate) fn strip_bullet(text: &str) -> &str {
    static BULLET: OnceLock<Regex> = OnceLock::new();
    let re = BULLET.get_or_init(|| {
        Regex::new(&format!(r"^[{WS}]*(?:[-*•]|[0-9]+[.)])[{WS}]+")).expect("bullet regex")
    });
    re.find(text).map_or(text, |m| &text[m.end()..])
}

/// `/[\p{L}\p{N}]/u` on one character.
pub(crate) fn is_letter_or_number(c: char) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^[\p{L}\p{N}]$").expect("letter or number"));
    let mut buf = [0u8; 4];
    re.is_match(c.encode_utf8(&mut buf))
}

/// A string's first line as JavaScript's `.` sees it: up to `\n`, `\r`, U+2028 or U+2029.
pub(crate) fn js_first_line_end(text: &str) -> usize {
    text.find(['\n', '\r', '\u{2028}', '\u{2029}'])
        .unwrap_or(text.len())
}

/// The primary rank ICU's root collation (what `localeCompare` uses in `en-US`) gives a printable
/// ASCII character: space, punctuation and symbols in ICU's order, then digits, then letters with
/// both cases on one rank. Read from the original with `[...].sort((a, b) => a.localeCompare(b))`.
fn ascii_primary(c: char) -> Option<usize> {
    const ORDER: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789abcdefghijklmnopqrstuvwxyz";
    ORDER.find(c.to_ascii_lowercase())
}

/// `a.localeCompare(b)` for the names of memory topic files.
///
/// Exact for printable ASCII (checked against the original on 600,000 random pairs and the recorded
/// `topicOrder` cases): primary ranks first, the shorter name first on a shared prefix, then the
/// first difference in case with lower case first. NOT ported: ICU's collation of anything else. A
/// character outside printable ASCII is ordered after every ASCII character, by code point, which
/// is not where ICU puts an accented or non-Latin letter.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    let rank = |c: char| match ascii_primary(c) {
        Some(rank) => (0u8, rank as u32),
        None => (1u8, c as u32),
    };
    let mut left = a.chars();
    let mut right = b.chars();
    loop {
        match (left.next(), right.next()) {
            (None, None) => break,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => match rank(x).cmp(&rank(y)) {
                Ordering::Equal => {}
                other => return other,
            },
        }
    }
    for (x, y) in a.chars().zip(b.chars()) {
        if x != y {
            return if x.is_ascii_lowercase() {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
    }
    Ordering::Equal
}
