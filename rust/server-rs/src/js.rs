//! The JavaScript object semantics the wire format depends on.
//!
//! The original builds every frame and every saved record by spreading and assigning plain objects,
//! so a key's place in the output is the place it was first set, including while its value was
//! `undefined`. Records are therefore kept as insertion-ordered maps, and `undefined` is a real value
//! in memory (the marker `approval-mode-rs` already uses) that serialization leaves out.

use std::fmt::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

pub type Obj = Map<String, Value>;

/// JavaScript `undefined` as a stored value.
pub fn undefined() -> Value {
    json!({ "$undefined": true })
}

pub fn is_undefined(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.len() == 1 && map.get("$undefined") == Some(&Value::Bool(true)))
}

/// What `JSON.stringify` keeps: no `undefined` properties, `null` for an `undefined` array item.
pub fn clean(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(_, item)| !is_undefined(item))
                .map(|(key, item)| (key.clone(), clean(item)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| {
                    if is_undefined(item) {
                        Value::Null
                    } else {
                        clean(item)
                    }
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

pub fn clean_obj(map: &Obj) -> Obj {
    match clean(&Value::Object(map.clone())) {
        Value::Object(map) => map,
        _ => Obj::new(),
    }
}

/// Cleans a single task object: omits only top-level internal `undefined()` slots while leaving
/// every defined JSON value untouched.
fn clean_task_obj(task: &Obj) -> Obj {
    task.iter()
        .filter(|(_, item)| !is_undefined(item))
        .map(|(key, item)| (key.clone(), item.clone()))
        .collect()
}

/// Cleans a bot record for persistence, wire responses, or live frames.
///
/// Unlike recursive [`clean`], this never treats `"visibility"` (or anything nested inside it) as
/// an internal `undefined()` placeholder: on disk and on the wire, `"visibility"` is always a raw
/// JSON value (or absent), so unsupported JSON objects such as `{"$undefined": true}` or
/// `{"people": [...], "extra": {"$undefined": true}}` are preserved verbatim rather than stripped.
pub fn clean_bot_obj(bot: &Obj) -> Obj {
    let mut out = Obj::with_capacity(bot.len());
    for (key, item) in bot {
        if key == "visibility" || key == "messages" {
            out.insert(key.clone(), item.clone());
            continue;
        }
        if is_undefined(item) {
            continue;
        }
        if key == "tasks"
            && let Value::Array(tasks) = item
        {
            let cleaned_tasks = tasks
                .iter()
                .map(|task| match task {
                    Value::Object(map) => Value::Object(clean_task_obj(map)),
                    other => other.clone(),
                })
                .collect();
            out.insert(key.clone(), Value::Array(cleaned_tasks));
            continue;
        }
        out.insert(key.clone(), item.clone());
    }
    out
}

/// Convenience wrapper returning [`clean_bot_obj`] as a `Value::Object`.
pub fn clean_bot_value(bot: &Obj) -> Value {
    Value::Object(clean_bot_obj(bot))
}

/// `JSON.stringify(value)` on an already-clean JSON value, without stripping `{"$undefined": true}`
/// objects that represent real persisted or wire JSON data.
pub fn stringify_raw(value: &Value) -> String {
    openmausbot_runtime::js::stringify(value)
}

/// `JSON.stringify(value)`, byte for byte.
pub fn stringify(value: &Value) -> String {
    openmausbot_runtime::js::stringify(&clean(value))
}

fn pretty(out: &mut String, value: &Value, depth: usize) {
    let pad = |out: &mut String, depth: usize| {
        out.push('\n');
        for _ in 0..depth {
            out.push_str("  ");
        }
    };
    match value {
        Value::Array(items) if !items.is_empty() => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                pad(out, depth + 1);
                pretty(out, item, depth + 1);
            }
            pad(out, depth);
            out.push(']');
        }
        Value::Object(map) if !map.is_empty() => {
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                pad(out, depth + 1);
                out.push_str(&openmausbot_runtime::js::stringify(&Value::String(
                    key.clone(),
                )));
                out.push_str(": ");
                pretty(out, item, depth + 1);
            }
            pad(out, depth);
            out.push('}');
        }
        other => out.push_str(&openmausbot_runtime::js::stringify(other)),
    }
}

/// `JSON.stringify(value, null, 2)`.
pub fn stringify_pretty(value: &Value) -> String {
    let mut out = String::new();
    pretty(&mut out, &clean(value), 0);
    out
}

/// `JSON.stringify(value, null, 2)` on raw JSON data without stripping `{"$undefined": true}` objects.
pub fn stringify_pretty_raw(value: &Value) -> String {
    let mut out = String::new();
    pretty(&mut out, value, 0);
    out
}

/// `Date.now()`.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// `crypto.randomUUID()`.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// A random index below `len` (`Math.floor(Math.random() * len)`).
pub fn random_index(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (uuid::Uuid::new_v4().as_u128() % len as u128) as usize
}

/// `new Date(ms).toISOString()`.
pub fn iso(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let of_day = ms.rem_euclid(86_400_000);
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let mut out = String::new();
    let _ = write!(
        out,
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3_600_000,
        of_day / 60_000 % 60,
        of_day / 1_000 % 60,
        of_day % 1_000
    );
    out
}

/// `Number.prototype.toString(36)` for a non-negative integer.
pub fn base36(mut n: u64) -> String {
    if n == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::new();
    while n > 0 {
        digits.push(b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % 36) as usize]);
        n /= 36;
    }
    digits.reverse();
    String::from_utf8(digits).unwrap_or_default()
}

/// `String.length`.
pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// `text.slice(start, end)` in UTF-16 code units, for non-negative bounds.
pub fn slice_utf16(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = end.min(units.len());
    if start >= end {
        return String::new();
    }
    String::from_utf16_lossy(&units[start..end])
}

/// `toolResultPrefix` (`server/tool-results.ts`): the first `chars` code units, never ending on half a pair.
pub fn tool_result_prefix(text: &str, chars: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut end = chars.min(units.len());
    if end > 0 && (0xd800..=0xdbff).contains(&units[end - 1]) {
        end -= 1;
    }
    String::from_utf16_lossy(&units[..end])
}

/// What JavaScript's `\s` matches, as the inside of a character class: `[{WS}]` is its `\s` and `[^{WS}]` its `\S`.
/// This engine's own `\s` is Unicode's White_Space, which takes U+0085 where JavaScript does not and leaves
/// U+FEFF where JavaScript takes it: a pattern ported from the original names this set, never `\s`.
pub const WS: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";

/// Whether `c` is in [`WS`] (JavaScript's `\s` and `String.prototype.trim()`).
pub fn is_ws(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

/// `String.prototype.trim()`: it strips [`WS`].
pub fn trim(text: &str) -> &str {
    text.trim_matches(is_ws)
}

/// JavaScript truthiness of a stored value.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_)) => true,
        Some(value @ Value::Object(_)) => !is_undefined(value),
    }
}

/// A property that is set: neither missing nor `undefined`.
pub fn get<'a>(map: &'a Obj, key: &str) -> Option<&'a Value> {
    map.get(key).filter(|value| !is_undefined(value))
}

pub fn get_str<'a>(map: &'a Obj, key: &str) -> Option<&'a str> {
    get(map, key).and_then(Value::as_str)
}

pub fn get_i64(map: &Obj, key: &str) -> Option<i64> {
    get(map, key).and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|f| f as i64)))
}

pub fn get_bool(map: &Obj, key: &str) -> bool {
    get(map, key) == Some(&Value::Bool(true))
}

/// `Object.assign(target, patch)`: a key already there keeps its place.
pub fn assign(target: &mut Obj, patch: &Obj) {
    for (key, value) in patch {
        target.insert(key.clone(), value.clone());
    }
}

/// `delete target[key]`, keeping the order of the rest.
pub fn delete(target: &mut Obj, key: &str) {
    target.shift_remove(key);
}

/// `{ ...map }` without the named keys (a rest destructuring).
pub fn without(map: &Obj, keys: &[&str]) -> Obj {
    map.iter()
        .filter(|(key, _)| !keys.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

pub fn obj(value: Value) -> Obj {
    match value {
        Value::Object(map) => map,
        _ => Obj::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stringify_leaves_undefined_out_and_keeps_order() {
        let mut record = Obj::new();
        record.insert("a".into(), json!(1));
        record.insert("avatarUrl".into(), undefined());
        record.insert("z".into(), json!([1, undefined()]));
        assert_eq!(
            stringify(&Value::Object(record.clone())),
            r#"{"a":1,"z":[1,null]}"#
        );
        record.insert("avatarUrl".into(), Value::Null);
        assert_eq!(
            stringify(&Value::Object(record)),
            r#"{"a":1,"avatarUrl":null,"z":[1,null]}"#
        );
    }

    #[test]
    fn pretty_matches_json_stringify_with_two_spaces() {
        assert_eq!(
            stringify_pretty(&json!({ "command": "echo hi" })),
            "{\n  \"command\": \"echo hi\"\n}"
        );
        assert_eq!(
            stringify_pretty(&json!([{ "type": "text", "text": "hi" }])),
            "[\n  {\n    \"type\": \"text\",\n    \"text\": \"hi\"\n  }\n]"
        );
        assert_eq!(
            stringify_pretty(&json!({ "a": [], "b": {}, "n": 1.0 })),
            "{\n  \"a\": [],\n  \"b\": {},\n  \"n\": 1\n}"
        );
    }

    #[test]
    fn iso_and_base36_match_javascript() {
        assert_eq!(iso(1_795_575_734_790), "2026-11-25T03:02:14.790Z");
        assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(base36(1_795_575_734_790), "mwvjfk06");
        assert_eq!(base36(35), "z");
    }

    #[test]
    fn prefix_never_splits_a_surrogate_pair() {
        assert_eq!(tool_result_prefix("a🚇b", 2), "a");
        assert_eq!(tool_result_prefix("a🚇b", 3), "a🚇");
        assert_eq!(slice_utf16("서울역 🚇", 1, 3), "울역");
    }

    #[test]
    fn clean_bot_preserves_raw_visibility_objects_while_omitting_internal_undefined_slots() {
        let mut bot = Obj::new();
        bot.insert("id".into(), json!("b1"));
        bot.insert("mascotFaceColor".into(), undefined());
        bot.insert("visibility".into(), json!({ "$undefined": true }));
        let mut task = Obj::new();
        task.insert("threadId".into(), json!("t1"));
        task.insert("turnStartedAt".into(), undefined());
        bot.insert("tasks".into(), Value::Array(vec![Value::Object(task)]));

        let cleaned = clean_bot_value(&bot);
        assert_eq!(
            stringify_raw(&cleaned),
            r#"{"id":"b1","visibility":{"$undefined":true},"tasks":[{"threadId":"t1"}]}"#
        );

        bot.insert(
            "visibility".into(),
            json!({ "people": ["alice@example.test"], "extra": { "$undefined": true } }),
        );
        assert_eq!(
            stringify_raw(&clean_bot_value(&bot)),
            r#"{"id":"b1","visibility":{"people":["alice@example.test"],"extra":{"$undefined":true}},"tasks":[{"threadId":"t1"}]}"#
        );

        bot.insert(
            "visibility".into(),
            json!({ "people": ["alice@example.test", { "$undefined": true }] }),
        );
        assert_eq!(
            stringify_raw(&clean_bot_value(&bot)),
            r#"{"id":"b1","visibility":{"people":["alice@example.test",{"$undefined":true}]},"tasks":[{"threadId":"t1"}]}"#
        );
    }
}
