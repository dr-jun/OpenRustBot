//! `JSON.parse` as the original's upkeep reads a model's answer and its own state files.
//!
//! `serde_json` differs from `JSON.parse` exactly where a hostile answer goes: a number too large
//! for a double is `Infinity` there and an error here, an integer written `1.0` or `1e2` is an
//! integer there, and an escaped lone surrogate is kept there and refused here. So the answers are
//! read by this small parser, which keeps every number as a double.
//!
//! Two differences remain and are deliberate:
//! - an escaped lone surrogate (`"\ud83d"`) becomes U+FFFD, the form it takes once written to disk;
//! - nesting deeper than [`MAX_DEPTH`] is a parse failure (the original has no limit).

/// A parsed JSON value with JavaScript's number type.
#[derive(Debug, Clone, PartialEq)]
pub enum Js {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Js>),
    /// Keys in the order `JSON.parse` first saw them; a repeated key keeps its place and takes the
    /// last value.
    Obj(Vec<(String, Js)>),
    /// A property set to `undefined` in memory (never read from a file): it keeps its place in
    /// the object, reads as absent, and is left out when written.
    Undefined,
}

pub const MAX_DEPTH: usize = 1_000;

impl Js {
    /// `value[key]` on an object; `None` is `undefined`.
    pub fn get(&self, key: &str) -> Option<&Js> {
        match self {
            Js::Obj(entries) => entries
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v)
                .filter(|v| !matches!(v, Js::Undefined)),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Js::Str(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Js]> {
        match self {
            Js::Arr(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Js::Num(n) => Some(*n),
            _ => None,
        }
    }

    /// `typeof value === "object" && value !== null` (an array is an object).
    pub fn is_object_like(&self) -> bool {
        matches!(self, Js::Obj(_) | Js::Arr(_))
    }

    /// `Number.isInteger(value)`, as the integer it is. `-0` is `0`.
    pub fn as_integer(&self) -> Option<i64> {
        match self {
            Js::Num(n) if n.is_finite() && n.fract() == 0.0 && n.abs() < 9.3e18 => Some(*n as i64),
            _ => None,
        }
    }

    /// `Number.isInteger(value)` alone: also true past what an `i64` holds.
    pub fn is_integer(&self) -> bool {
        matches!(self, Js::Num(n) if n.is_finite() && n.fract() == 0.0)
    }

    /// JavaScript truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            Js::Null | Js::Undefined => false,
            Js::Bool(flag) => *flag,
            Js::Num(n) => *n != 0.0 && !n.is_nan(),
            Js::Str(text) => !text.is_empty(),
            Js::Arr(_) | Js::Obj(_) => true,
        }
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    text: &'a str,
    at: usize,
}

impl Parser<'_> {
    fn skip_ws(&mut self) {
        while matches!(self.bytes.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn literal(&mut self, word: &str, value: Js) -> Option<Js> {
        if self.text[self.at..].starts_with(word) {
            self.at += word.len();
            Some(value)
        } else {
            None
        }
    }

    fn number(&mut self) -> Option<Js> {
        let start = self.at;
        if self.bytes.get(self.at) == Some(&b'-') {
            self.at += 1;
        }
        match self.bytes.get(self.at) {
            Some(b'0') => self.at += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.bytes.get(self.at), Some(b'0'..=b'9')) {
                    self.at += 1;
                }
            }
            _ => return None,
        }
        if self.bytes.get(self.at) == Some(&b'.') {
            self.at += 1;
            let digits = self.at;
            while matches!(self.bytes.get(self.at), Some(b'0'..=b'9')) {
                self.at += 1;
            }
            if self.at == digits {
                return None;
            }
        }
        if matches!(self.bytes.get(self.at), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.bytes.get(self.at), Some(b'+' | b'-')) {
                self.at += 1;
            }
            let digits = self.at;
            while matches!(self.bytes.get(self.at), Some(b'0'..=b'9')) {
                self.at += 1;
            }
            if self.at == digits {
                return None;
            }
        }
        self.text[start..self.at].parse::<f64>().ok().map(Js::Num)
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.text.get(self.at..self.at + 4)?;
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        self.at += 4;
        u32::from_str_radix(digits, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let rest = &self.text[self.at..];
            let c = rest.chars().next()?;
            match c {
                '"' => {
                    self.at += 1;
                    return Some(out);
                }
                '\\' => {
                    self.at += 1;
                    let escape = *self.bytes.get(self.at)?;
                    self.at += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let unit = self.hex4()?;
                            if (0xD800..0xDC00).contains(&unit) {
                                let after = self.at;
                                let low = if self.text[self.at..].starts_with("\\u") {
                                    self.at += 2;
                                    self.hex4()
                                } else {
                                    None
                                };
                                match low {
                                    Some(low) if (0xDC00..0xE000).contains(&low) => {
                                        let code =
                                            0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                                        out.push(char::from_u32(code)?);
                                    }
                                    _ => {
                                        // A lone high surrogate; whatever follows is read again.
                                        self.at = after;
                                        out.push('\u{FFFD}');
                                    }
                                }
                            } else if (0xDC00..0xE000).contains(&unit) {
                                out.push('\u{FFFD}');
                            } else {
                                out.push(char::from_u32(unit)?);
                            }
                        }
                        _ => return None,
                    }
                }
                c if (c as u32) < 0x20 => return None,
                c => {
                    out.push(c);
                    self.at += c.len_utf8();
                }
            }
        }
    }
}

enum Frame {
    Arr(Vec<Js>),
    Obj(Vec<(String, Js)>, String),
}

fn set_key(entries: &mut Vec<(String, Js)>, key: String, value: Js) {
    match entries.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = value,
        None => entries.push((key, value)),
    }
}

/// `JSON.parse(text)`; `None` where it throws.
pub fn parse(text: &str) -> Option<Js> {
    let mut p = Parser {
        bytes: text.as_bytes(),
        text,
        at: 0,
    };
    let mut stack: Vec<Frame> = Vec::new();
    // Each turn of the outer loop reads one value, then closes as many containers as end with it.
    'value: loop {
        p.skip_ws();
        let mut value = match *p.bytes.get(p.at)? {
            b'[' => {
                p.at += 1;
                p.skip_ws();
                if p.bytes.get(p.at) == Some(&b']') {
                    p.at += 1;
                    Js::Arr(Vec::new())
                } else {
                    if stack.len() >= MAX_DEPTH {
                        return None;
                    }
                    stack.push(Frame::Arr(Vec::new()));
                    continue 'value;
                }
            }
            b'{' => {
                p.at += 1;
                p.skip_ws();
                if p.bytes.get(p.at) == Some(&b'}') {
                    p.at += 1;
                    Js::Obj(Vec::new())
                } else {
                    if stack.len() >= MAX_DEPTH || p.bytes.get(p.at) != Some(&b'"') {
                        return None;
                    }
                    let key = p.string()?;
                    p.skip_ws();
                    if p.bytes.get(p.at) != Some(&b':') {
                        return None;
                    }
                    p.at += 1;
                    stack.push(Frame::Obj(Vec::new(), key));
                    continue 'value;
                }
            }
            b'"' => Js::Str(p.string()?),
            b't' => p.literal("true", Js::Bool(true))?,
            b'f' => p.literal("false", Js::Bool(false))?,
            b'n' => p.literal("null", Js::Null)?,
            _ => p.number()?,
        };
        loop {
            p.skip_ws();
            match stack.last_mut() {
                None => return (p.at == p.bytes.len()).then_some(value),
                Some(Frame::Arr(items)) => {
                    items.push(value);
                    match p.bytes.get(p.at)? {
                        b',' => {
                            p.at += 1;
                            continue 'value;
                        }
                        b']' => {
                            p.at += 1;
                            let Some(Frame::Arr(items)) = stack.pop() else {
                                return None;
                            };
                            value = Js::Arr(items);
                        }
                        _ => return None,
                    }
                }
                Some(Frame::Obj(entries, key)) => {
                    set_key(entries, std::mem::take(key), value);
                    match p.bytes.get(p.at)? {
                        b',' => {
                            p.at += 1;
                            p.skip_ws();
                            if p.bytes.get(p.at) != Some(&b'"') {
                                return None;
                            }
                            *key = p.string()?;
                            p.skip_ws();
                            if p.bytes.get(p.at) != Some(&b':') {
                                return None;
                            }
                            p.at += 1;
                            continue 'value;
                        }
                        b'}' => {
                            p.at += 1;
                            let Some(Frame::Obj(entries, _)) = stack.pop() else {
                                return None;
                            };
                            value = Js::Obj(entries);
                        }
                        _ => return None,
                    }
                }
            }
        }
    }
}

/// The JSON a model's answer holds, as `parseContradictions` and `parseMoves` look for it: the
/// first fenced block if there is one, else the whole answer, from its first `{` to its last `}`.
pub(crate) fn object_payload(text: &str) -> Option<Js> {
    let candidate = fenced_or_whole(text);
    let start = candidate.find('{')?;
    let end = candidate.rfind('}')?;
    if end <= start {
        return None;
    }
    parse(&candidate[start..=end])
}

/// `(fenced ? fenced[1] : trimmed).trim()` with `/```(?:json)?\s*([\s\S]*?)```/`.
pub(crate) fn fenced_or_whole(text: &str) -> &str {
    use super::text::WS;
    use std::sync::OnceLock;
    static FENCED: OnceLock<regex::Regex> = OnceLock::new();
    let re = FENCED.get_or_init(|| {
        regex::Regex::new(&format!(r"```(?:json)?[{WS}]*((?s:.*?))```")).expect("fenced regex")
    });
    let trimmed = crate::js::trim(text);
    match re.captures(trimmed).and_then(|caps| caps.get(1)) {
        Some(inner) => crate::js::trim(inner.as_str()),
        None => trimmed,
    }
}

/// A number as `JSON.stringify` would write it and `serde_json` read it back: an integer when it
/// is one, `null` when it is not finite.
pub(crate) fn number_value(n: f64) -> serde_json::Value {
    if !n.is_finite() {
        serde_json::Value::Null
    } else if n.fract() == 0.0 && (0.0..1.8e19).contains(&n) {
        serde_json::Value::from(n as u64)
    } else if n.fract() == 0.0 && n.abs() < 9.2e18 {
        serde_json::Value::from(n as i64)
    } else {
        serde_json::Number::from_f64(n).map_or(serde_json::Value::Null, serde_json::Value::Number)
    }
}

impl Js {
    /// The value as `serde_json` holds it. A number that is not finite becomes `null`, as
    /// `JSON.stringify` writes it.
    pub fn to_value(&self) -> serde_json::Value {
        match self {
            Js::Null | Js::Undefined => serde_json::Value::Null,
            Js::Bool(flag) => serde_json::Value::Bool(*flag),
            Js::Num(n) => number_value(*n),
            Js::Str(text) => serde_json::Value::String(text.clone()),
            Js::Arr(items) => serde_json::Value::Array(items.iter().map(Js::to_value).collect()),
            Js::Obj(entries) => serde_json::Value::Object(
                entries
                    .iter()
                    .filter(|(_, value)| !matches!(value, Js::Undefined))
                    .map(|(key, value)| (key.clone(), value.to_value()))
                    .collect(),
            ),
        }
    }

    /// An object from its properties, in order.
    pub fn object<const N: usize>(entries: [(&str, Js); N]) -> Js {
        Js::Obj(
            entries
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
        )
    }

    pub fn string(text: &str) -> Js {
        Js::Str(text.to_owned())
    }

    pub fn number(n: usize) -> Js {
        Js::Num(n as f64)
    }

    /// `JSON.stringify(value)`, or `JSON.stringify(value, null, 2)` when `pretty`: JavaScript's
    /// number form, a key that is an array index before the other keys, `undefined` left out of
    /// an object and `null` in a list, a number that is not finite as `null`.
    pub fn stringify(&self, pretty: bool) -> String {
        let mut out = String::new();
        self.write(&mut out, pretty, 0);
        out
    }

    fn write(&self, out: &mut String, pretty: bool, depth: usize) {
        let newline = |out: &mut String, depth: usize| {
            if pretty {
                out.push('\n');
                out.push_str(&"  ".repeat(depth));
            }
        };
        match self {
            Js::Null | Js::Undefined => out.push_str("null"),
            Js::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
            Js::Num(n) => out.push_str(&openmausbot_runtime::js::stringify(&number_value(*n))),
            Js::Str(text) => out.push_str(&openmausbot_runtime::js::stringify(
                &serde_json::Value::String(text.clone()),
            )),
            Js::Arr(items) if items.is_empty() => out.push_str("[]"),
            Js::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(out, depth + 1);
                    item.write(out, pretty, depth + 1);
                }
                newline(out, depth);
                out.push(']');
            }
            Js::Obj(entries) => {
                let mut kept: Vec<&(String, Js)> = entries
                    .iter()
                    .filter(|(_, value)| !matches!(value, Js::Undefined))
                    .collect();
                // An object lists its array-index keys first, in number order (a stable sort
                // keeps the rest as they were written).
                kept.sort_by_key(|(key, _)| array_index(key).map_or((1, 0), |index| (0, index)));
                if kept.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push('{');
                for (i, (key, value)) in kept.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    newline(out, depth + 1);
                    out.push_str(&openmausbot_runtime::js::stringify(
                        &serde_json::Value::String(key.clone()),
                    ));
                    out.push(':');
                    if pretty {
                        out.push(' ');
                    }
                    value.write(out, pretty, depth + 1);
                }
                newline(out, depth);
                out.push('}');
            }
        }
    }
}

/// A property name that is an array index to JavaScript: a whole number below 2^32 - 1 written
/// the one canonical way.
pub(crate) fn array_index(key: &str) -> Option<u32> {
    if key.is_empty()
        || (key.len() > 1 && key.starts_with('0'))
        || !key.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    key.parse::<u32>().ok().filter(|index| *index < u32::MAX)
}
