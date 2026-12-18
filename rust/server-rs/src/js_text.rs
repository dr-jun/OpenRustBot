//! JavaScript's text rules that the ports of the original's failure words stand on, beyond
//! [`crate::js`]: its regular expressions, `JSON.parse`, a number as text, and a moment in the
//! words `toLocaleString("en-US", …)` gives it.
//!
//! # Regular expressions
//!
//! [`regex`] takes a pattern as the original writes it (its `source`, copied) and gives the same
//! matches on text a Rust string can hold. What differs between the two languages is translated,
//! never left to a flag:
//!
//! - `\b`, `\w`, `\d` are ASCII; `\s` is JavaScript's white space (U+FEFF is, U+0085 is not).
//! - `.` stops at `\n`, `\r`, U+2028 and U+2029.
//! - `^` and `$` are the ends of the whole text.
//! - With the `i` flag, an ASCII letter matches its two ASCII cases and nothing else. (Unicode
//!   folding would let `s` match U+017F and `k` match U+212A, which the original's does not.)
//! - Nothing limits how far a pattern backtracks, as nothing does in the original.
//!
//! One rule is left to the caller: the original counts in UTF-16 units, so `.{0,40}` passes 40
//! units and an emoji is two. A pattern that counts what an emoji can be is run on [`units`].
//!
//! Not ported: the `u`, `s`, `m` and `y` flags, named groups, `\B`, `\cX`, `\0`, a negated class
//! escape inside a class other than `[\s\S]`, and a letter that is not ASCII under `i`. The
//! original's patterns here use none; [`regex`] refuses them instead of guessing.
//!
//! # A text a Rust string cannot hold
//!
//! A JavaScript string may hold half of a surrogate pair. A Rust string never does: such a half
//! arrives here as U+FFFD, and where the original cuts a pair in two the half it keeps is U+FFFD
//! here. The recorded cases are written the same way (`scripts/record-errors.mjs`).

use std::borrow::Cow;

use serde_json::{Map, Value};

/// `\s`, and what `trim()` strips (shared with [`crate::js::WS`]).
pub fn is_space(c: char) -> bool {
    crate::js::is_ws(c)
}

/// `text.replace(/\s+/g, " ").trim()`.
pub fn one_spaced(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut gap = false;
    for c in text.chars() {
        if is_space(c) {
            gap = true;
        } else {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        }
    }
    out
}

const WORDS: &str = "A-Za-z0-9_";
const DIGITS: &str = "0-9";
const LINE_ENDS: &str = "\n\r\u{2028}\u{2029}";
/// `\b` for fancy-regex, which has no ASCII word boundary of its own.
const BOUNDARY_AROUND: &str =
    "(?:(?<=[A-Za-z0-9_])(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])(?=[A-Za-z0-9_]))";
/// `\b` for the regex crate.
const BOUNDARY_ASCII: &str = "(?-u:\\b)";

/// A regular expression of the original.
///
/// One with a look-around or a back-reference runs in fancy-regex, which backtracks as the
/// original's engine does (and is given no limit on that, as the original has none); any other
/// runs in the regex crate, in time linear in the text.
#[derive(Debug)]
pub struct Pattern(Engine);

#[derive(Debug)]
enum Engine {
    Linear(regex::Regex),
    Backtracking(fancy_regex::Regex),
}

/// One match of a [`Pattern`]: where it and its groups lie in the text.
#[derive(Debug, Clone)]
pub struct Found<'t> {
    text: &'t str,
    spans: Vec<Option<(usize, usize)>>,
}

impl<'t> Found<'t> {
    /// What group `index` matched (0 is the whole match); none for a group that took no part.
    pub fn get(&self, index: usize) -> Option<&'t str> {
        let (start, end) = (*self.spans.get(index)?)?;
        Some(&self.text[start..end])
    }

    /// Where the whole match starts, in bytes of the text.
    pub fn start(&self) -> usize {
        self.spans[0].map_or(0, |(start, _)| start)
    }

    /// Where the whole match ends.
    pub fn end(&self) -> usize {
        self.spans[0].map_or(0, |(_, end)| end)
    }
}

impl Pattern {
    /// `re.test(text)`.
    pub fn test(&self, text: &str) -> bool {
        match &self.0 {
            Engine::Linear(re) => re.is_match(text),
            // INFALLIBLE: the pattern is constant and has no backtracking limit.
            Engine::Backtracking(re) => re.is_match(text).unwrap_or(false),
        }
    }

    /// `re.exec(text)`.
    pub fn find<'t>(&self, text: &'t str) -> Option<Found<'t>> {
        self.find_from(text, 0)
    }

    /// `re.exec(text)` of a global expression whose `lastIndex` is `from` (a byte of the text).
    pub fn find_from<'t>(&self, text: &'t str, from: usize) -> Option<Found<'t>> {
        let spans = match &self.0 {
            Engine::Linear(re) => {
                let found = re.captures_at(text, from)?;
                (0..found.len())
                    .map(|group| found.get(group).map(|m| (m.start(), m.end())))
                    .collect()
            }
            Engine::Backtracking(re) => {
                let found = re.captures_from_pos(text, from).ok().flatten()?;
                (0..found.len())
                    .map(|group| found.get(group).map(|m| (m.start(), m.end())))
                    .collect()
            }
        };
        Some(Found { text, spans })
    }

    /// `text.replace(re, "")`: the text without the first match.
    pub fn strip_first(&self, text: &str) -> String {
        match self.find(text) {
            Some(found) => format!("{}{}", &text[..found.start()], &text[found.end()..]),
            None => text.to_owned(),
        }
    }
}

/// A regular expression of the original, from its `source` and whether it has the `i` flag.
///
/// # Panics
///
/// On a pattern this does not translate (see the module's "Not ported"): every pattern is a
/// constant, and the tests build each one.
pub fn regex(source: &str, ignore_case: bool) -> Pattern {
    let backtracks = ["(?=", "(?!", "(?<=", "(?<!"]
        .iter()
        .any(|around| source.contains(around))
        || source
            .as_bytes()
            .windows(2)
            .any(|pair| pair[0] == b'\\' && pair[1].is_ascii_digit());
    let translated = translate(source, ignore_case, backtracks);
    let fail = |error: String| -> ! { panic!("pattern /{source}/ as {translated:?}: {error}") };
    // INFALLIBLE: every pattern is a constant the tests build.
    Pattern(if backtracks {
        Engine::Backtracking(
            fancy_regex::RegexBuilder::new(&translated)
                .backtrack_limit(usize::MAX)
                .build()
                .unwrap_or_else(|error| fail(error.to_string())),
        )
    } else {
        Engine::Linear(
            regex::Regex::new(&translated).unwrap_or_else(|error| fail(error.to_string())),
        )
    })
}

fn set(out: &mut String, in_class: bool, negated: bool, members: &str, source: &str) {
    match (in_class, negated) {
        (true, false) => out.push_str(members),
        (false, false) => {
            out.push('[');
            out.push_str(members);
            out.push(']');
        }
        (false, true) => {
            out.push_str("[^");
            out.push_str(members);
            out.push(']');
        }
        (true, true) => panic!("pattern /{source}/: a negated escape inside a class"),
    }
}

fn translate(source: &str, ignore_case: bool, backtracks: bool) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len() * 2);
    let mut in_class = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '\\' => {
                let escaped = *chars
                    .get(i)
                    .unwrap_or_else(|| panic!("pattern /{source}/ ends in a backslash"));
                i += 1;
                match escaped {
                    'b' if !in_class => {
                        out.push_str(if backtracks {
                            BOUNDARY_AROUND
                        } else {
                            BOUNDARY_ASCII
                        });
                    }
                    'd' => set(&mut out, in_class, false, DIGITS, source),
                    'D' => set(&mut out, in_class, true, DIGITS, source),
                    'w' => set(&mut out, in_class, false, WORDS, source),
                    'W' => set(&mut out, in_class, true, WORDS, source),
                    's' => set(&mut out, in_class, false, crate::js::WS, source),
                    'S' => set(&mut out, in_class, true, crate::js::WS, source),
                    'n' | 'r' | 't' => {
                        out.push('\\');
                        out.push(escaped);
                    }
                    '1'..='9' if !in_class => {
                        out.push('\\');
                        out.push(escaped);
                    }
                    '/' => out.push('/'),
                    _ if escaped.is_ascii_punctuation() => {
                        out.push('\\');
                        out.push(escaped);
                    }
                    _ => panic!("pattern /{source}/: \\{escaped} is not translated"),
                }
            }
            '[' if !in_class => {
                if chars[i..].starts_with(&['\\', 's', '\\', 'S', ']']) {
                    out.push_str("[\u{0}-\u{10ffff}]");
                    i += 5;
                    continue;
                }
                in_class = true;
                out.push('[');
                if chars.get(i) == Some(&'^') {
                    out.push('^');
                    i += 1;
                }
            }
            ']' if in_class => {
                in_class = false;
                out.push(']');
            }
            // Inside a class the original reads these as themselves; fancy-regex reads a nested
            // class or a set operation.
            '[' | '&' | '~' if in_class => {
                out.push('\\');
                out.push(c);
            }
            '.' if !in_class => set(&mut out, false, true, LINE_ENDS, source),
            '^' if !in_class => out.push_str("\\A"),
            '$' if !in_class => out.push_str("\\z"),
            '(' if !in_class => {
                out.push('(');
                if chars.get(i) == Some(&'?') {
                    let rest: String = chars[i..].iter().take(3).collect();
                    let prefix = ["?<=", "?<!", "?:", "?=", "?!"]
                        .into_iter()
                        .find(|prefix| rest.starts_with(prefix))
                        .unwrap_or_else(|| {
                            panic!("pattern /{source}/: a group that is not translated")
                        });
                    out.push_str(prefix);
                    i += prefix.len();
                }
            }
            _ if ignore_case && c.is_ascii_alphabetic() => {
                let (lower, upper) = (c.to_ascii_lowercase(), c.to_ascii_uppercase());
                if !in_class {
                    out.extend(['[', lower, upper, ']']);
                } else if chars.get(i) == Some(&'-')
                    && chars.get(i + 1).is_some_and(char::is_ascii_alphabetic)
                {
                    let end = chars[i + 1];
                    assert!(
                        end.is_ascii_lowercase() == c.is_ascii_lowercase(),
                        "pattern /{source}/: a range across cases"
                    );
                    i += 2;
                    out.extend([lower, '-', end.to_ascii_lowercase()]);
                    out.extend([upper, '-', end.to_ascii_uppercase()]);
                } else {
                    out.extend([lower, upper]);
                }
            }
            _ => {
                assert!(
                    !(ignore_case && c.is_alphabetic()),
                    "pattern /{source}/: {c} under the i flag"
                );
                out.push(c);
            }
        }
    }
    assert!(!in_class, "pattern /{source}/: an open class");
    out
}

/// A pattern of the original, built once: `pattern!(name, r"source", ignore_case)` makes
/// `fn name() -> &'static Pattern`.
macro_rules! pattern {
    ($name:ident, $source:expr, $ignore_case:expr) => {
        fn $name() -> &'static $crate::js_text::Pattern {
            static RE: std::sync::OnceLock<$crate::js_text::Pattern> = std::sync::OnceLock::new();
            RE.get_or_init(|| $crate::js_text::regex($source, $ignore_case))
        }
    };
}
pub(crate) use pattern;

/// `re.test(text)`.
pub fn test(re: &Pattern, text: &str) -> bool {
    re.test(text)
}

/// The text as the original's expressions count it, one place per UTF-16 unit: a character
/// outside the Basic Multilingual Plane becomes two U+FFFD. Only for a match or a capture that is
/// ASCII: the places of this text are not the places of `text`.
pub fn units(text: &str) -> Cow<'_, str> {
    if text.chars().all(|c| c.len_utf16() == 1) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if c.len_utf16() == 1 {
            out.push(c);
        } else {
            out.push_str("\u{fffd}\u{fffd}");
        }
    }
    Cow::Owned(out)
}

/// `String(number)`.
pub fn number_string(n: f64) -> String {
    if n.is_nan() {
        "NaN".to_owned()
    } else if n.is_infinite() {
        if n > 0.0 { "Infinity" } else { "-Infinity" }.to_owned()
    } else {
        // For a finite number `JSON.stringify` writes what `String` does.
        crate::js::stringify_raw(&number_value(n))
    }
}

/// `String(value)` for a value that came out of JSON.
pub fn to_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(n) => number_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(text) => text.clone(),
        // `Array.prototype.join`: nothing for a null item.
        Value::Array(items) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    to_string(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// A number as `JSON.stringify` writes it: a whole one without a fraction, and `null` for one
/// that is not finite.
pub fn number_value(n: f64) -> Value {
    if n == 0.0 {
        Value::from(0)
    } else if n.fract() == 0.0 && n.abs() < 9.0e15 {
        Value::from(n as i64)
    } else {
        serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

/// `Math.round`: a half goes up.
pub fn round(n: f64) -> f64 {
    let floor = n.floor();
    if n - floor >= 0.5 { floor + 1.0 } else { floor }
}

/// `JSON.parse(text)`, or none where it throws.
///
/// It reads what `JSON.parse` reads and `serde_json` refuses (a number too large for a double,
/// half a surrogate pair in a `\u` escape, any depth), because the original asks only whether a
/// body is JSON and what its first levels say. Three things are kept differently, none of which
/// those questions reach: a number that is not finite is `null`, half a pair is U+FFFD, and a
/// value more than [`JSON_KEPT_DEPTH`] levels down is read and kept as `null`.
pub fn json_parse(text: &str) -> Option<Value> {
    json_parse_kept(text, JSON_KEPT_DEPTH).map(|(value, _)| value)
}

/// [`json_parse`] keeping `depth` levels of arrays and objects; `true` beside the value when
/// something deeper was read and kept as `null`.
pub fn json_parse_kept(text: &str, depth: usize) -> Option<(Value, bool)> {
    enum Open {
        Array(Vec<Value>),
        Object(Map<String, Value>, String),
    }
    let bytes = text.as_bytes();
    let mut at = 0;
    let mut open: Vec<Open> = Vec::new();
    let mut cut = false;
    let skip = |at: &mut usize| {
        while matches!(bytes.get(*at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            *at += 1;
        }
    };
    let key = |at: &mut usize| -> Option<String> {
        skip(at);
        let key = json_string(text, at)?;
        skip(at);
        (bytes.get(*at) == Some(&b':')).then(|| *at += 1)?;
        Some(key)
    };
    loop {
        skip(&mut at);
        let mut value = match *bytes.get(at)? {
            b'{' => {
                at += 1;
                skip(&mut at);
                if bytes.get(at) == Some(&b'}') {
                    at += 1;
                    Value::Object(Map::new())
                } else {
                    let first = key(&mut at)?;
                    open.push(Open::Object(Map::new(), first));
                    continue;
                }
            }
            b'[' => {
                at += 1;
                skip(&mut at);
                if bytes.get(at) == Some(&b']') {
                    at += 1;
                    Value::Array(Vec::new())
                } else {
                    open.push(Open::Array(Vec::new()));
                    continue;
                }
            }
            b'"' => Value::String(json_string(text, &mut at)?),
            b't' => json_word(bytes, &mut at, b"true", Value::Bool(true))?,
            b'f' => json_word(bytes, &mut at, b"false", Value::Bool(false))?,
            b'n' => json_word(bytes, &mut at, b"null", Value::Null)?,
            b'-' | b'0'..=b'9' => json_number(text, &mut at)?,
            _ => return None,
        };
        // The value goes into what holds it, and closes that when it was its last.
        loop {
            let kept = open.len() <= depth;
            cut |= !kept;
            match open.last_mut() {
                None => {
                    skip(&mut at);
                    return (at == bytes.len()).then_some((value, cut));
                }
                Some(Open::Array(items)) => {
                    if kept {
                        items.push(value);
                    }
                    skip(&mut at);
                    match *bytes.get(at)? {
                        b',' => {
                            at += 1;
                            break;
                        }
                        b']' => at += 1,
                        _ => return None,
                    }
                }
                Some(Open::Object(map, name)) => {
                    if kept {
                        map.insert(std::mem::take(name), value);
                    }
                    skip(&mut at);
                    match *bytes.get(at)? {
                        b',' => {
                            at += 1;
                            *name = key(&mut at)?;
                            break;
                        }
                        b'}' => at += 1,
                        _ => return None,
                    }
                }
            }
            value = match open.pop() {
                Some(Open::Array(items)) if kept => Value::Array(items),
                Some(Open::Object(map, _)) if kept => Value::Object(map),
                _ => Value::Null,
            };
        }
    }
}

/// How many levels of arrays and objects [`json_parse`] keeps.
pub const JSON_KEPT_DEPTH: usize = 8;

fn json_word(bytes: &[u8], at: &mut usize, word: &[u8], value: Value) -> Option<Value> {
    bytes[*at..].starts_with(word).then(|| {
        *at += word.len();
        value
    })
}

fn json_number(text: &str, at: &mut usize) -> Option<Value> {
    let bytes = text.as_bytes();
    let start = *at;
    let digits = |at: &mut usize| {
        let from = *at;
        while bytes.get(*at).is_some_and(u8::is_ascii_digit) {
            *at += 1;
        }
        *at - from
    };
    if bytes.get(*at) == Some(&b'-') {
        *at += 1;
    }
    if bytes.get(*at) == Some(&b'0') {
        *at += 1;
    } else if digits(at) == 0 {
        return None;
    }
    if bytes.get(*at) == Some(&b'.') {
        *at += 1;
        if digits(at) == 0 {
            return None;
        }
    }
    if matches!(bytes.get(*at), Some(b'e' | b'E')) {
        *at += 1;
        if matches!(bytes.get(*at), Some(b'+' | b'-')) {
            *at += 1;
        }
        if digits(at) == 0 {
            return None;
        }
    }
    Some(number_value(text[start..*at].parse::<f64>().ok()?))
}

fn json_string(text: &str, at: &mut usize) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.get(*at) != Some(&b'"') {
        return None;
    }
    *at += 1;
    let mut units: Vec<u16> = Vec::new();
    let mut out = String::new();
    let flush = |units: &mut Vec<u16>, out: &mut String| {
        if !units.is_empty() {
            out.push_str(&String::from_utf16_lossy(units));
            units.clear();
        }
    };
    loop {
        let rest = &text[*at..];
        let c = rest.chars().next()?;
        *at += c.len_utf8();
        match c {
            '"' => {
                flush(&mut units, &mut out);
                return Some(out);
            }
            '\\' => {
                let escaped = *bytes.get(*at)?;
                *at += 1;
                let plain = match escaped {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\u{8}',
                    b'f' => '\u{c}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => {
                        let hex = text.get(*at..*at + 4)?;
                        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return None;
                        }
                        *at += 4;
                        units.push(u16::from_str_radix(hex, 16).ok()?);
                        continue;
                    }
                    _ => return None,
                };
                flush(&mut units, &mut out);
                out.push(plain);
            }
            c if (c as u32) < 0x20 => return None,
            c => {
                flush(&mut units, &mut out);
                out.push(c);
            }
        }
    }
}

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;
/// The Gregorian calendar repeats, weekdays and all, every 400 years.
const CYCLE_MS: i64 = 146_097 * DAY_MS;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// The moment `new Date(ms)` holds, or none for an invalid date.
fn time_value(ms: f64) -> Option<i64> {
    (ms.is_finite() && ms.abs() <= 8.64e15).then(|| ms.trunc() as i64)
}

/// A zone as `Intl.DateTimeFormat` takes one: an offset (`+05:30`, `-0800`, `+05`), or a name of
/// the time zone database in any case. The database asked is this computer's own (jiff), where
/// the original asks ICU's: a name only one of the two knows is read differently. Known: ICU's
/// `SystemV/AST4` and its like are zones to the original and not here.
fn zone(name: &str) -> Option<jiff::tz::TimeZone> {
    let bytes = name.as_bytes();
    if let [sign @ (b'+' | b'-'), rest @ ..] = bytes {
        let two = |digits: &[u8]| -> Option<i32> {
            (digits.len() == 2 && digits.iter().all(u8::is_ascii_digit))
                .then(|| i32::from(digits[0] - b'0') * 10 + i32::from(digits[1] - b'0'))
        };
        let (hours, minutes) = match rest.len() {
            2 => (two(rest)?, 0),
            4 => (two(&rest[..2])?, two(&rest[2..])?),
            5 if rest[2] == b':' => (two(&rest[..2])?, two(&rest[3..])?),
            _ => return None,
        };
        if hours > 23 || minutes > 59 {
            return None;
        }
        let seconds = (hours * 3600 + minutes * 60) * if *sign == b'-' { -1 } else { 1 };
        return jiff::tz::Offset::from_seconds(seconds)
            .ok()
            .map(jiff::tz::TimeZone::fixed);
    }
    // Names the time zone database files hold and ICU does not take as zones.
    const NOT_ZONES: [&str; 4] = ["factory", "posixrules", "localtime", "etc/unknown"];
    if name.is_empty()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'/' | b'+' | b'-'))
        || NOT_ZONES.contains(&name.to_ascii_lowercase().as_str())
    {
        return None;
    }
    jiff::tz::db().get(name).ok()
}

/// Whether `new Intl.DateTimeFormat("en-US", { timeZone })` takes the zone.
pub fn is_time_zone(name: &str) -> bool {
    zone(name).is_some()
}

/// The zone `new Intl.DateTimeFormat("en-US", { timeZone })` takes, as [`is_time_zone`] reads it.
pub fn time_zone(name: &str) -> Option<jiff::tz::TimeZone> {
    zone(name)
}

/// `new Date(ms).toLocaleString("en-US", { month: "short", day: "numeric", hour: "numeric",
/// minute: "2-digit", timeZone })`: "Nov 29, 1:08 AM", "Invalid Date" for a moment no `Date`
/// holds, and none where it throws because the zone is not one.
pub fn local_minute(ms: f64, time_zone: &str) -> Option<String> {
    let Some(mut ms) = time_value(ms) else {
        return Some("Invalid Date".to_owned());
    };
    let zone = zone(time_zone)?;
    // jiff holds the years -9999 to 9999 and a Date 270,000 more each way. A zone's rules repeat
    // with the calendar, so a moment outside is read a whole number of 400-year cycles nearer.
    const NEAR: i64 = 15 * CYCLE_MS;
    if ms > NEAR {
        ms -= (ms - NEAR).div_euclid(CYCLE_MS) * CYCLE_MS + CYCLE_MS;
    } else if ms < -NEAR {
        ms += (-NEAR - ms).div_euclid(CYCLE_MS) * CYCLE_MS + CYCLE_MS;
    }
    let at = jiff::Timestamp::from_millisecond(ms).ok()?.to_zoned(zone);
    let hour = at.hour();
    Some(format!(
        "{} {}, {}:{:02} {}",
        MONTHS[(at.month() - 1) as usize],
        at.day(),
        if hour % 12 == 0 { 12 } else { hour % 12 },
        at.minute(),
        if hour < 12 { "AM" } else { "PM" }
    ))
}

/// `new Date(ms).toISOString().slice(0, 16).replace("T", " ")`, for a moment a `Date` holds.
pub fn utc_minute(ms: f64) -> String {
    let ms = time_value(ms).unwrap_or(0);
    let (days, in_day) = (ms.div_euclid(DAY_MS), ms.rem_euclid(DAY_MS));
    // Days to a civil date (Howard Hinnant's `civil_from_days`).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{}{:06}", if year < 0 { '-' } else { '+' }, year.abs())
    };
    let whole = format!(
        "{year}-{month:02}-{day:02}T{:02}:{:02}",
        in_day / (60 * MINUTE_MS),
        in_day / MINUTE_MS % 60
    );
    crate::js::slice_utf16(&whole, 0, 16).replace('T', " ")
}

/// When something resets, as the original says it in three places: in `time_zone` with its name,
/// or in UTC when the zone is not one. The second answer is whether the zone was one.
pub fn reset_words(ms: f64, time_zone: &str) -> (String, bool) {
    match local_minute(ms, time_zone) {
        Some(words) => (format!("{words} ({time_zone})"), true),
        None => (format!("{} UTC", utc_minute(ms)), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_reads_as_the_original_reads_it() {
        let limit = regex(r"\busage limit\b", true);
        assert!(test(&limit, "Usage LIMIT reached"));
        assert!(!test(&limit, "u\u{17f}age limit"));
        // "é" is no word character to the original, so a word ends before it and starts after it.
        assert!(test(&limit, "usage limité"));
        assert!(test(&limit, "éusage limit"));
        assert!(!test(&limit, "usage limits"));
        let space = regex(r"^a\sb$", false);
        assert!(test(&space, "a\u{feff}b"));
        assert!(!test(&space, "a\u{85}b"));
        assert!(!test(&space, "a b\n"));
        let class = regex(r"^[{[][a-c\d.-]+$", true);
        assert!(test(&class, "[aB3.-"));
        assert!(!test(&class, "[d"));
        let back = regex(r#"^(["']?)x\1$"#, false);
        assert!(test(&back, "'x'"));
        assert!(!test(&back, "'x\""));
        let dot = regex(r"^a.b$", false);
        assert!(!test(&dot, "a\u{2028}b"));
        assert!(test(&regex(r"^a[\s\S]b$", false), "a\u{2028}b"));
    }

    #[test]
    fn numbers_read_and_write_as_javascript_does() {
        for (n, text) in [
            (0.0, "0"),
            (-0.0, "0"),
            (1.5, "1.5"),
            (-120000.0, "-120000"),
            (1e21, "1e+21"),
            (1e-7, "1e-7"),
            (123456789012345680000.0, "123456789012345680000"),
            (0.000001, "0.000001"),
            (1.25e-7, "1.25e-7"),
            (f64::INFINITY, "Infinity"),
        ] {
            assert_eq!(number_string(n), text);
        }
        assert_eq!(round(2.5), 3.0);
        assert_eq!(round(-2.5), -2.0);
        assert_eq!(round(0.49999999999999994), 0.0);
    }
}
