//! The JavaScript string and number rules the original server's answers depend on.
//!
//! OpenMausBot v0.1.177 is a Node.js server: lengths and offsets are UTF-16 code units, `trim()` and
//! `/\s/` use ECMAScript's white space set (not Unicode `White_Space`), `Number(text)` has its own
//! grammar, and a string cut in the middle of a surrogate pair is serialized with a `\udXXX` escape.
//! Answering byte for byte as the original does means following these rules, not Rust's.

use serde::{Serialize, Serializer};
use serde_json::Value;
use serde_json::value::RawValue;

/// ECMAScript `WhiteSpace` and `LineTerminator`: what `String.prototype.trim` strips and `/\s/` matches.
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

fn is_js_whitespace_unit(unit: u16) -> bool {
    // Every ECMAScript white space character is in the Basic Multilingual Plane.
    char::from_u32(u32::from(unit)).is_some_and(is_js_whitespace)
}

/// `text.trim()`.
pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// `Number(text)` for a string.
///
/// Follows `StringToNumber`: white space is trimmed, the empty string is `0`, `Infinity` is spelled
/// exactly so, `0x`/`0o`/`0b` literals take no sign, and anything else that is not a decimal literal
/// is `NaN`. Rust's own parser also takes `inf`, `nan` and `infinity` in any case, which JavaScript
/// does not.
pub fn js_number(text: &str) -> f64 {
    let trimmed = js_trim(text);
    if trimmed.is_empty() {
        return 0.0;
    }
    if let Some(radix_digits) = radix_literal(trimmed) {
        return radix_digits;
    }
    let (negative, body) = match trimmed.as_bytes()[0] {
        b'+' => (false, &trimmed[1..]),
        b'-' => (true, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let magnitude = if body == "Infinity" {
        f64::INFINITY
    } else if is_decimal_literal(body) {
        // The grammar check above leaves only what Rust parses with the same correctly rounded result.
        body.parse::<f64>().unwrap_or(f64::NAN)
    } else {
        return f64::NAN;
    };
    if negative { -magnitude } else { magnitude }
}

fn radix_literal(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'0' {
        return None;
    }
    let radix = match bytes[1] {
        b'x' | b'X' => 16,
        b'o' | b'O' => 8,
        b'b' | b'B' => 2,
        _ => return None,
    };
    let digits = &text[2..];
    if digits.is_empty() {
        return Some(f64::NAN);
    }
    let mut value = 0.0_f64;
    for c in digits.chars() {
        let Some(digit) = c.to_digit(radix) else {
            return Some(f64::NAN);
        };
        value = value * f64::from(radix) + f64::from(digit);
    }
    Some(value)
}

/// `StrUnsignedDecimalLiteral` without the `Infinity` alternative: digits, an optional fraction, an
/// optional exponent, with at least one digit before the exponent.
fn is_decimal_literal(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut at = 0;
    let digits = |at: &mut usize| {
        let start = *at;
        while *at < bytes.len() && bytes[*at].is_ascii_digit() {
            *at += 1;
        }
        *at - start
    };
    let whole = digits(&mut at);
    let mut fraction = 0;
    if at < bytes.len() && bytes[at] == b'.' {
        at += 1;
        fraction = digits(&mut at);
    }
    if whole + fraction == 0 {
        return false;
    }
    if at < bytes.len() && (bytes[at] == b'e' || bytes[at] == b'E') {
        at += 1;
        if at < bytes.len() && (bytes[at] == b'+' || bytes[at] == b'-') {
            at += 1;
        }
        if digits(&mut at) == 0 {
            return false;
        }
    }
    at == bytes.len()
}

/// JavaScript truthiness of a parsed JSON value.
pub fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// A JavaScript string: UTF-16 code units, which may hold a lone surrogate after a `slice`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JsString(Vec<u16>);

impl JsString {
    pub fn from_units(units: Vec<u16>) -> Self {
        Self(units)
    }

    pub fn units(&self) -> &[u16] {
        &self.0
    }

    /// `text.length`.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `text.slice(start, end)` for offsets inside the string.
    pub fn slice(&self, start: usize, end: usize) -> JsString {
        let end = end.min(self.0.len());
        let start = start.min(end);
        JsString(self.0[start..end].to_vec())
    }

    /// The text for display: a lone surrogate becomes U+FFFD.
    pub fn to_string_lossy(&self) -> String {
        String::from_utf16_lossy(&self.0)
    }

    /// `text.replace(/\s+/g, " ")`.
    pub fn collapse_whitespace(&self) -> JsString {
        let mut out = Vec::with_capacity(self.0.len());
        let mut in_run = false;
        for &unit in &self.0 {
            if is_js_whitespace_unit(unit) {
                if !in_run {
                    out.push(u16::from(b' '));
                }
                in_run = true;
            } else {
                out.push(unit);
                in_run = false;
            }
        }
        JsString(out)
    }

    /// `text.trim()`.
    pub fn trim(&self) -> JsString {
        let units = &self.0;
        let start = units
            .iter()
            .position(|&u| !is_js_whitespace_unit(u))
            .unwrap_or(units.len());
        let end = units
            .iter()
            .rposition(|&u| !is_js_whitespace_unit(u))
            .map_or(start, |last| last + 1);
        JsString(units[start..end].to_vec())
    }

    /// `text.toLowerCase()`. A lone surrogate is neither cased nor case-ignorable, so it passes
    /// through and ends the context of the final-sigma rule on both sides.
    pub fn to_lowercase(&self) -> JsString {
        let mut out = Vec::with_capacity(self.0.len());
        let mut run = String::new();
        let flush = |run: &mut String, out: &mut Vec<u16>| {
            if !run.is_empty() {
                out.extend(run.to_lowercase().encode_utf16());
                run.clear();
            }
        };
        for decoded in char::decode_utf16(self.0.iter().copied()) {
            match decoded {
                Ok(c) => run.push(c),
                Err(lone) => {
                    flush(&mut run, &mut out);
                    out.push(lone.unpaired_surrogate());
                }
            }
        }
        flush(&mut run, &mut out);
        JsString(out)
    }

    /// `text.indexOf(needle)`.
    pub fn index_of(&self, needle: &JsString) -> Option<usize> {
        if needle.0.is_empty() {
            return Some(0);
        }
        if needle.0.len() > self.0.len() {
            return None;
        }
        self.0
            .windows(needle.0.len())
            .position(|window| window == needle.0.as_slice())
    }

    /// The code points of `for (const character of text)`, each with its length in code units and the
    /// length of its own `toLowerCase()`. A lone surrogate is one code point of length one.
    pub fn code_points(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        char::decode_utf16(self.0.iter().copied()).map(|decoded| match decoded {
            Ok(c) => (
                c.len_utf16(),
                c.to_lowercase().map(char::len_utf16).sum::<usize>(),
            ),
            Err(_) => (1, 1),
        })
    }

    pub fn concat(parts: &[&JsString]) -> JsString {
        let mut out = Vec::with_capacity(parts.iter().map(|p| p.0.len()).sum());
        for part in parts {
            out.extend_from_slice(&part.0);
        }
        JsString(out)
    }

    /// `JSON.stringify(text)`: the quoted literal, a lone surrogate written as `\udXXX`.
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(self.0.len() + 2);
        out.push('"');
        for decoded in char::decode_utf16(self.0.iter().copied()) {
            match decoded {
                Ok('"') => out.push_str("\\\""),
                Ok('\\') => out.push_str("\\\\"),
                Ok('\u{0008}') => out.push_str("\\b"),
                Ok('\u{000C}') => out.push_str("\\f"),
                Ok('\n') => out.push_str("\\n"),
                Ok('\r') => out.push_str("\\r"),
                Ok('\t') => out.push_str("\\t"),
                Ok(c) if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                Ok(c) => out.push(c),
                Err(lone) => out.push_str(&format!("\\u{:04x}", lone.unpaired_surrogate())),
            }
        }
        out.push('"');
        out
    }
}

impl From<&str> for JsString {
    fn from(text: &str) -> Self {
        JsString(text.encode_utf16().collect())
    }
}

impl Serialize for JsString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // A lone surrogate has no `str` form, so the literal is handed to serde_json as written.
        let raw = RawValue::from_string(self.to_json()).map_err(serde::ser::Error::custom)?;
        raw.serialize(serializer)
    }
}

/// `text.length` of a Rust string.
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_follows_string_to_number() {
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number("  12  "), 12.0);
        assert_eq!(js_number("\u{feff}7"), 7.0);
        assert_eq!(js_number("1e2"), 100.0);
        assert_eq!(js_number(".5"), 0.5);
        assert_eq!(js_number("5."), 5.0);
        assert_eq!(js_number("-0x10").to_bits(), f64::NAN.to_bits());
        assert_eq!(js_number("0x10"), 16.0);
        assert_eq!(js_number("0b101"), 5.0);
        assert_eq!(js_number("0o17"), 15.0);
        assert_eq!(js_number("-Infinity"), f64::NEG_INFINITY);
        assert!(js_number("infinity").is_nan());
        assert!(js_number("inf").is_nan());
        assert!(js_number("nan").is_nan());
        assert!(js_number("NaN").is_nan());
        assert!(js_number("1_000").is_nan());
        assert!(js_number("1e").is_nan());
        assert!(js_number(".").is_nan());
        assert!(js_number("12px").is_nan());
        assert!(js_number("+-1").is_nan());
        assert!(js_number("-0").is_sign_negative());
    }

    #[test]
    fn trim_uses_the_ecmascript_white_space_set() {
        // U+FEFF is white space in JavaScript and not in Unicode; U+0085 is the reverse.
        assert_eq!(js_trim("\u{feff} a \u{3000}"), "a");
        assert_eq!(js_trim("\u{0085}a\u{0085}"), "\u{0085}a\u{0085}");
        assert_eq!(js_trim(" \t\n "), "");
    }

    #[test]
    fn a_split_surrogate_pair_is_escaped_as_json_stringify_escapes_it() {
        let text = JsString::from("a🚇b");
        assert_eq!(text.len(), 4);
        let cut = text.slice(2, 4); // the low surrogate of 🚇, then "b"
        assert_eq!(cut.to_json(), "\"\\ude87b\"");
        assert_eq!(cut.to_string_lossy(), "\u{fffd}b");
        assert_eq!(serde_json::to_string(&cut).unwrap(), "\"\\ude87b\"");
        assert_eq!(
            serde_json::to_string(&JsString::from("q\"\\\n\u{1}é")).unwrap(),
            "\"q\\\"\\\\\\n\\u0001é\""
        );
    }

    #[test]
    fn lowercase_keeps_lone_surrogates_and_the_final_sigma_rule() {
        assert_eq!(
            JsString::from("ΌΣΟΣ").to_lowercase(),
            JsString::from("όσος")
        );
        let mut units: Vec<u16> = "AΣ".encode_utf16().collect();
        units.push(0xd83d);
        units.extend("Σ".encode_utf16());
        let lowered = JsString::from_units(units).to_lowercase();
        let mut expected: Vec<u16> = "aς".encode_utf16().collect();
        expected.push(0xd83d);
        expected.extend("σ".encode_utf16());
        assert_eq!(lowered.units(), expected.as_slice());
    }

    #[test]
    fn whitespace_runs_collapse_and_trim() {
        let text = JsString::from("  a \n\t b\u{00a0}\u{feff}c  ");
        assert_eq!(text.collapse_whitespace(), JsString::from(" a b c "));
        assert_eq!(text.collapse_whitespace().trim(), JsString::from("a b c"));
        assert_eq!(JsString::from("   ").trim(), JsString::from(""));
    }

    #[test]
    fn truthiness() {
        for falsy in ["null", "false", "0", "0.0", "\"\""] {
            assert!(!js_truthy(&serde_json::from_str(falsy).unwrap()), "{falsy}");
        }
        for truthy in ["true", "1", "-2.5", "\"0\"", "[]", "{}"] {
            assert!(
                js_truthy(&serde_json::from_str(truthy).unwrap()),
                "{truthy}"
            );
        }
    }
}
