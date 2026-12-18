//! The JavaScript semantics the stored file and the answers depend on.

use std::borrow::Cow;
use std::io;

use serde::Serialize;
use serde_json::ser::{CompactFormatter, Formatter, PrettyFormatter};
use serde_json::{Map, Value};

/// What `String.prototype.trim` removes: white space and line terminators.
pub fn is_space(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

/// `text.trim()`.
pub fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `text.length`: UTF-16 code units.
pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// `text.slice(0, units)`. Where JavaScript would keep half of a surrogate pair, U+FFFD stands for it:
/// a Rust string cannot hold the half, and `read` below gives the same for one the original stored.
pub fn slice_units(text: &str, units: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let len = c.len_utf16();
        if used + len > units {
            if used < units {
                out.push('\u{fffd}');
            }
            break;
        }
        out.push(c);
        used += len;
    }
    out
}

fn is_decimal(unsigned: &str) -> bool {
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(at) => (&unsigned[..at], Some(&unsigned[at + 1..])),
        None => (unsigned, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    digits(whole)
        && digits(fraction)
        && !(whole.is_empty() && fraction.is_empty())
        && exponent.is_none_or(|exponent| {
            let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
            !exponent.is_empty() && digits(exponent)
        })
}

/// `Number(text)`.
pub fn to_number(text: &str) -> f64 {
    let text = trim(text);
    if text.is_empty() {
        return 0.0;
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = text.strip_prefix(prefix) {
            if digits.is_empty() {
                return f64::NAN;
            }
            return digits
                .chars()
                .try_fold(0.0_f64, |sum, c| {
                    c.to_digit(radix)
                        .map(|digit| sum * f64::from(radix) + f64::from(digit))
                })
                .unwrap_or(f64::NAN);
        }
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    if unsigned == "Infinity" {
        return if text.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    if !is_decimal(unsigned) {
        return f64::NAN;
    }
    text.parse().unwrap_or(f64::NAN)
}

/// `String(value)` of a number.
pub fn number_text(value: f64) -> String {
    ryu_js::Buffer::new().format(value).to_owned()
}

/// serde_json's layout with JavaScript's numbers: `1000`, never `1000.0`, and `1e+21`.
struct Js<F>(F);

impl<F: Formatter> Formatter for Js<F> {
    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(ryu_js::Buffer::new().format(value).as_bytes())
    }
    fn begin_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.begin_array(writer)
    }
    fn end_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.end_array(writer)
    }
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.0.begin_array_value(writer, first)
    }
    fn end_array_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.end_array_value(writer)
    }
    fn begin_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.begin_object(writer)
    }
    fn end_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.end_object(writer)
    }
    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.0.begin_object_key(writer, first)
    }
    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.begin_object_value(writer)
    }
    fn end_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.end_object_value(writer)
    }
}

fn write<F: Formatter>(value: &Value, formatter: F) -> String {
    let mut out = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, Js(formatter));
    // A `Value` written into memory: nothing in it can fail.
    let _ = value.serialize(&mut serializer);
    String::from_utf8(out).unwrap_or_default()
}

/// `JSON.stringify(value)`.
pub fn stringify(value: &Value) -> String {
    write(value, CompactFormatter)
}

/// `JSON.stringify(value, null, 2)`.
pub fn stringify_pretty(value: &Value) -> String {
    write(value, PrettyFormatter::new())
}

/// A number as JSON holds it: a JavaScript number that is not finite is written `null`.
pub fn number(value: f64) -> Value {
    Value::from(value)
}

/// Whether `key` is an ECMAScript array index: canonical decimal integer in `0..=4_294_967_294`.
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    if !key.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let parsed = key.parse::<u32>().ok()?;
    (parsed != u32::MAX).then_some(parsed)
}

/// `Object.keys(object)`: canonical array indices in ascending numeric order first, then remaining
/// string keys in insertion order (ECMAScript `OrdinaryOwnPropertyKeys`).
pub fn object_keys(map: &Map<String, Value>) -> Vec<&str> {
    let mut indices: Vec<(u32, &str)> = Vec::new();
    let mut others: Vec<&str> = Vec::new();
    for key in map.keys() {
        if let Some(index) = array_index(key) {
            indices.push((index, key.as_str()));
        } else {
            others.push(key.as_str());
        }
    }
    indices.sort_by_key(|(index, _)| *index);
    let mut out = Vec::with_capacity(map.len());
    out.extend(indices.into_iter().map(|(_, key)| key));
    out.extend(others);
    out
}

fn hex4(bytes: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(bytes.get(..4)?).ok()?;
    if !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(text, 16).ok()
}

/// JSON text for a Rust parser. `JSON.parse` reads `"\ud83d"` as half of a surrogate pair and keeps it;
/// a Rust string cannot, and a parser that refuses the text would lose every session in the file for
/// one cut-off label. Each such half is read as U+FFFD.
pub fn without_lone_surrogates(text: &str) -> Cow<'_, str> {
    if !text.contains("\\u") {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            out.push(bytes[at]);
            at += 1;
            continue;
        }
        if bytes.get(at + 1) != Some(&b'u') {
            // Any other escape, `\\` among them: the character after the backslash is not one to read.
            out.extend_from_slice(&bytes[at..(at + 2).min(bytes.len())]);
            at += 2;
            continue;
        }
        let Some(unit) = hex4(&bytes[at + 2..]) else {
            out.extend_from_slice(&bytes[at..at + 2]);
            at += 2;
            continue;
        };
        let low_follows = bytes.get(at + 6) == Some(&b'\\')
            && bytes.get(at + 7) == Some(&b'u')
            && bytes
                .get(at + 8..)
                .and_then(hex4)
                .is_some_and(|next| (0xdc00..=0xdfff).contains(&next));
        match unit {
            0xd800..=0xdbff if low_follows => {
                out.extend_from_slice(&bytes[at..at + 12]);
                at += 12;
            }
            0xd800..=0xdfff => {
                out.extend_from_slice(b"\\ufffd");
                at += 6;
            }
            _ => {
                out.extend_from_slice(&bytes[at..at + 6]);
                at += 6;
            }
        }
    }
    // Only ASCII escapes were replaced by ASCII, so the text is still UTF-8.
    Cow::Owned(String::from_utf8(out).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_are_written_as_javascript_writes_them() {
        assert_eq!(
            stringify(&json!([1000.0, 1.5, 1e21, -0.0, 0.1, f64::NAN])),
            "[1000,1.5,1e+21,0,0.1,null]"
        );
        assert_eq!(
            stringify_pretty(&json!({ "a": [1.0, "x"], "b": {}, "c": [] })),
            "{\n  \"a\": [\n    1,\n    \"x\"\n  ],\n  \"b\": {},\n  \"c\": []\n}"
        );
    }

    #[test]
    fn number_reads_what_javascript_reads() {
        for (text, value) in [
            ("30", 30.0),
            (" 30\n", 30.0),
            ("+30", 30.0),
            ("3e1", 30.0),
            ("30.0", 30.0),
            ("30.", 30.0),
            ("0x1e", 30.0),
            ("0b11110", 30.0),
            ("", 0.0),
        ] {
            assert_eq!(to_number(text), value, "{text:?}");
        }
        for text in ["30 days", "3_0", "0x", "+0x1e", "1e", ".", "thirty", "1,5"] {
            assert!(to_number(text).is_nan(), "{text:?}");
        }
    }

    #[test]
    fn a_slice_counts_utf16_units() {
        assert_eq!(slice_units("abc", 2), "ab");
        assert_eq!(slice_units("a😀b", 3), "a😀");
        assert_eq!(slice_units("a😀b", 2), "a\u{fffd}");
        assert_eq!(utf16_len("a😀b"), 4);
    }

    #[test]
    fn half_a_surrogate_pair_is_read_as_the_replacement_character() {
        // (text as the file holds it, text as it is given to the parser)
        for (stored, read) in [
            (r#""\ud83d\ude00""#, r#""\ud83d\ude00""#),
            (r#""a\ud83d""#, r#""a\ufffd""#),
            (r#""\ude00b""#, r#""\ufffdb""#),
            (r#""\\ud83d""#, r#""\\ud83d""#),
            (r#""\ud83d\u0041""#, r#""\ufffd\u0041""#),
            (r#""\ud83d\ud83d\ude00""#, r#""\ufffd\ud83d\ude00""#),
            (r#""\u00e9 \n \ud83""#, r#""\u00e9 \n \ud83""#),
        ] {
            assert_eq!(without_lone_surrogates(stored), read, "{stored}");
        }
    }

    #[test]
    fn object_keys_match_ecmascript_property_order() {
        let value: Value = serde_json::from_str(
            r#"{"z":1,"10":2,"2":3,"0":4,"01":5,"-1":6,"4294967294":7,"4294967295":8,"a":9}"#,
        )
        .unwrap();
        let keys = object_keys(value.as_object().unwrap());
        assert_eq!(
            keys,
            vec![
                "0",
                "2",
                "10",
                "4294967294",
                "z",
                "01",
                "-1",
                "4294967295",
                "a"
            ]
        );
    }
}
