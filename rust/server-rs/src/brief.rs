//! The brief's record of when the person was last here (`server/host/brief.ts`: `createBrief`'s state and its save,
//! and `active`), for `POST /api/presence/active` (F10, K202).
//!
//! `brief.json` is read once, when the server starts, as the original's zod schema reads it: a file the schema
//! refuses, or one that is not JSON, starts the brief afresh (`{version:1,important:[],dismissed:[],preps:[]}`); the
//! keys the schema does not name are dropped, and the kept ones come in the schema's order. An arrival sets
//! `lastActiveAt` (and the person's zone when it changed), and the state is written as `JSON.stringify(state) + "\n"`
//! at mode 0600 when the arrival is a return, the first of the day, the first since the server started, or a minute
//! after the last write. A key the state did not hold yet is added at its end, as JavaScript adds it.
//!
//! Not ported (the route answers 501 before anything changes):
//! - An arrival that would show the brief while it may be on: the brief's card (`render`) is not ported. The brief may
//!   be on where connected apps are set up (the original makes the briefing routine itself then) or where
//!   `routines.json` names a routine that delivers to the brief, or cannot be read.
//! - A zone the original reads with ICU's time zone data and this port with this computer's: a name this port does
//!   not know (ICU knows names the database dropped, such as `SystemV/AST4` and `US/Pacific-New`), and the `posix/`
//!   and `right/` copies this computer's database holds and ICU does not.
//! - A `brief.json` that holds half a surrogate pair in a string it keeps: written back, it would not be the same.
//! - The person's language (`language`, `relabel`): the route answers 501 for a ping that says it.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::js::{Obj, stringify_raw};
use crate::js_text::{json_parse, number_value};
use crate::zod::code_points;

pub const BRIEF_FILE: &str = "brief.json";
const MINUTE: f64 = 60_000.0;
/// `AWAY_MS`: back after this long away, the person returned.
pub const AWAY_MS: f64 = 3.0 * 60.0 * MINUTE;
const PERSIST_EVERY_MS: f64 = MINUTE;
const CLOCK_SKEW_MS: f64 = 5.0 * MINUTE;
const MAX_ROWS: usize = 60;
const EARLIER_CARDS: usize = 14;

type Field = (&'static str, bool, fn(&Value) -> Option<Value>);

/// `z.string().max(max)`: its length counted in code points.
fn text(value: &Value, max: usize) -> Option<Value> {
    let text = value.as_str()?;
    (code_points(text) <= max).then(|| Value::String(text.to_owned()))
}

/// `id`: `z.string().min(1).max(512)`.
fn id(value: &Value) -> Option<Value> {
    let text = value.as_str()?;
    (1..=512)
        .contains(&code_points(text))
        .then(|| Value::String(text.to_owned()))
}

/// `at`: `z.number().finite().nonnegative()`, kept as `JSON.stringify` writes it.
fn at(value: &Value) -> Option<Value> {
    let Value::Number(number) = value else {
        return None;
    };
    let n = number.as_f64()?;
    (n.is_finite() && n >= 0.0).then(|| number_value(n))
}

fn day(value: &Value) -> Option<Value> {
    text(value, 10)
}

/// `z.object(shape)`: the named keys in the shape's order, each as its schema keeps it; the others dropped.
fn object(value: &Value, shape: &[Field]) -> Option<Value> {
    let given = value.as_object()?;
    let mut kept = Obj::new();
    for (key, required, schema) in shape {
        match given.get(*key) {
            Some(value) => {
                kept.insert((*key).to_owned(), schema(value)?);
            }
            None if *required => return None,
            None => {}
        }
    }
    Some(Value::Object(kept))
}

/// `z.array(item).max(max)`.
fn list(value: &Value, max: usize, item: fn(&Value) -> Option<Value>) -> Option<Value> {
    let items = value.as_array()?;
    let kept = items.iter().map(item).collect::<Option<Vec<Value>>>()?;
    (kept.len() <= max).then_some(Value::Array(kept))
}

fn home(value: &Value) -> Option<Value> {
    object(value, &[("botId", true, id), ("threadId", true, id)])
}

fn card(value: &Value) -> Option<Value> {
    object(
        value,
        &[
            ("day", true, day),
            ("botId", true, id),
            ("threadId", true, id),
            ("messageId", true, id),
            ("postedAt", true, at),
        ],
    )
}

fn earlier(value: &Value) -> Option<Value> {
    list(value, EARLIER_CARDS, |item| {
        object(item, &[("threadId", true, id), ("messageId", true, id)])
    })
}

fn important(value: &Value) -> Option<Value> {
    list(value, MAX_ROWS, |item| {
        object(
            item,
            &[
                ("messageId", true, id),
                ("threadId", true, id),
                ("at", true, at),
                ("judgedAt", true, at),
                ("needsReply", true, |value| {
                    value.is_boolean().then(|| value.clone())
                }),
                ("app", false, |value| {
                    matches!(value.as_str(), Some("gmail" | "outlook")).then(|| value.clone())
                }),
            ],
        )
    })
}

fn dismissed(value: &Value) -> Option<Value> {
    list(value, MAX_ROWS, |item| {
        object(
            item,
            &[
                ("messageId", true, id),
                ("from", true, |value| text(value, 320)),
                ("at", true, at),
            ],
        )
    })
}

fn preps(value: &Value) -> Option<Value> {
    list(value, MAX_ROWS, |item| {
        object(item, &[("key", true, id), ("at", true, at)])
    })
}

/// `stateSchema.safeParse(value)`: the state the original keeps, or none where the schema refuses the value.
pub fn parse_state(value: &Value) -> Option<Obj> {
    let shape: &[Field] = &[
        ("version", true, |value| {
            (value.as_f64() == Some(1.0)).then(|| Value::from(1))
        }),
        ("timeZone", false, |value| text(value, 128)),
        ("language", false, |value| text(value, 35)),
        ("lastActiveAt", false, at),
        ("home", false, home),
        ("introducedOn", false, day),
        ("card", false, card),
        ("earlier", false, earlier),
        ("important", true, important),
        ("dismissed", true, dismissed),
        ("preps", true, preps),
        ("notified", false, |value| {
            list(value, 200, |item| text(item, 600))
        }),
        ("morningOn", false, day),
        ("morningLine", false, |value| {
            object(
                value,
                &[("day", true, day), ("text", true, |value| text(value, 400))],
            )
        }),
    ];
    match object(value, shape)? {
        Value::Object(state) => Some(state),
        _ => None,
    }
}

/// The state a brief starts from.
pub fn fresh() -> Obj {
    let mut state = Obj::new();
    state.insert("version".into(), Value::from(1));
    state.insert("important".into(), Value::Array(Vec::new()));
    state.insert("dismissed".into(), Value::Array(Vec::new()));
    state.insert("preps".into(), Value::Array(Vec::new()));
    state
}

fn holds_replacement(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\u{fffd}'),
        Value::Array(items) => items.iter().any(holds_replacement),
        Value::Object(map) => map.values().any(holds_replacement),
        _ => false,
    }
}

/// Whether the text escapes a surrogate (`\uD800` to `\uDFFF`), paired or not.
fn escapes_surrogate(text: &str) -> bool {
    text.as_bytes().windows(4).any(|four| {
        four[0] == b'\\'
            && four[1] == b'u'
            && four[2].eq_ignore_ascii_case(&b'd')
            && matches!(four[3].to_ascii_lowercase(), b'8'..=b'9' | b'a'..=b'f')
    })
}

/// The state a file's text gives (none where the original starts afresh), and whether it may hold half a surrogate
/// pair in a string it keeps.
pub fn read_state(text: &str) -> Option<(Obj, bool)> {
    let state = parse_state(&json_parse(text)?)?;
    let unkept = escapes_surrogate(text) && holds_replacement(&Value::Object(state.clone()));
    Some((state, unkept))
}

/// `localDate(ms, zone)`: the day it is there.
fn local_date(ms: f64, zone: &jiff::tz::TimeZone) -> Option<jiff::civil::Date> {
    let at = jiff::Timestamp::from_millisecond(ms.trunc() as i64).ok()?;
    Some(at.to_zoned(zone.clone()).date())
}

/// A zone the original's ICU and this port read the same, or none where they may not.
pub fn known_zone(name: &str) -> Option<jiff::tz::TimeZone> {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("posix/") || lower.starts_with("right/") {
        return None;
    }
    crate::js_text::time_zone(name)
}

pub struct Brief {
    file: PathBuf,
    state: Obj,
    /// Read from a file that may hold half a surrogate pair in a string it keeps.
    unkept: bool,
    /// `persistedAt`: when this process last wrote the state.
    persisted_at: Option<f64>,
}

impl Brief {
    /// `createBrief`: the state as the file holds it when the server starts.
    pub fn open(data_dir: &Path) -> Self {
        let file = data_dir.join(BRIEF_FILE);
        let (state, unkept) = match std::fs::read(&file) {
            Ok(bytes) => read_state(&String::from_utf8_lossy(&bytes)).unwrap_or_else(|| {
                eprintln!(
                    "brief: {} is not a brief file; starting fresh",
                    file.display()
                );
                (fresh(), false)
            }),
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("brief: {} is unreadable; starting fresh", file.display());
                }
                (fresh(), false)
            }
        };
        Self {
            file,
            state,
            unkept,
            persisted_at: None,
        }
    }

    /// The state as it would be written now.
    pub fn state(&self) -> &Obj {
        &self.state
    }

    /// `active(source, zone)` for a ping without a language, where `zone` is one the route found valid: whether the
    /// person returned after [`AWAY_MS`] away. `brief_may_be_on` is asked only when the arrival would show the brief,
    /// and says why that cannot be answered here. `Err` is what is not ported; nothing has changed then.
    pub fn active(
        &mut self,
        now: f64,
        zone: Option<&str>,
        host: &jiff::tz::TimeZone,
        brief_may_be_on: impl FnOnce() -> Option<String>,
    ) -> Result<bool, String> {
        if self.unkept {
            return Err(
                "a brief.json that may hold half a surrogate pair: this port would not write it back as the original does"
                    .to_owned(),
            );
        }
        let at = now;
        let stored = self.state.get("timeZone").and_then(Value::as_str);
        let new_zone = zone.filter(|zone| Some(*zone) != stored);
        let zone_now = new_zone.or(stored);
        let previous = self.state.get("lastActiveAt").and_then(Value::as_f64);
        let skewed = previous.is_some_and(|previous| previous > at + CLOCK_SKEW_MS);
        let returned = previous.is_some_and(|previous| !skewed && at - previous >= AWAY_MS);
        let first_today = match previous {
            None => true,
            Some(_) if skewed => false,
            Some(previous) => {
                // `validZone(state.timeZone) ?? hostTimeZone()`.
                let zone = match zone_now {
                    None | Some("") => host.clone(),
                    Some(name) => known_zone(name).ok_or_else(|| {
                        format!("the brief's time zone {name:?}, which this port may read differently from the original")
                    })?,
                };
                let then = local_date(previous, &zone);
                let today = local_date(at, &zone);
                if then.is_none() || today.is_none() {
                    return Err("a moment the brief's day cannot be read for".to_owned());
                }
                then != today
            }
        };
        if returned || first_today {
            // `render`: nothing while the brief is off.
            if let Some(reason) = brief_may_be_on() {
                return Err(reason);
            }
        }
        if let Some(zone) = new_zone {
            self.state
                .insert("timeZone".into(), Value::String(zone.to_owned()));
        }
        self.state.insert("lastActiveAt".into(), number_value(at));
        if returned
            || first_today
            || self
                .persisted_at
                .is_none_or(|persisted| at - persisted >= PERSIST_EVERY_MS)
        {
            self.save(at);
        }
        Ok(returned)
    }

    fn save(&mut self, now: f64) {
        self.persisted_at = Some(now);
        let text = format!("{}\n", stringify_raw(&Value::Object(self.state.clone())));
        if let Err(error) = crate::store::write_atomic(&self.file, &text) {
            eprintln!("brief: could not save {}: {error}", self.file.display());
        }
    }
}

/// The day it is in `zone` at `ms`, as `localDate` writes it (`YYYY-MM-DD`).
pub fn local_day(ms: f64, zone: &jiff::tz::TimeZone) -> Option<String> {
    let date = local_date(ms, zone)?;
    Some(format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        date.month(),
        date.day()
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::test_folder::TempFolder;

    fn cases() -> Value {
        serde_json::from_str(include_str!("../tests/data/brief-cases.json"))
            .expect("recorded cases")
    }

    /// `scripts/record-brief.mjs`: how ICU reads each zone, against how this port does.
    #[test]
    fn zones_are_read_as_icu_reads_them_or_not_at_all() {
        let mut unknown = Vec::new();
        for zone in cases()["zones"].as_array().expect("zones") {
            let name = zone["name"].as_str().expect("name");
            let valid = zone["valid"].as_bool().expect("valid");
            match known_zone(name) {
                // Never a zone ICU does not take: that would be a silent wrong day.
                Some(_) if !valid => panic!("{name:?} is a zone here and not to ICU"),
                Some(tz) => {
                    let moments = [
                        1_790_000_000_000.0,
                        1_772_953_140_000.0,
                        1_791_041_400_000.0,
                        1_798_761_599_999.0,
                        0.0,
                    ];
                    let days: Vec<Value> = moments
                        .iter()
                        .map(|ms| json!(local_day(*ms, &tz)))
                        .collect();
                    assert_eq!(Value::Array(days), zone["days"], "{name}");
                }
                // A zone ICU takes and this port does not know is answered 501 by the route.
                None if valid => unknown.push(name.to_owned()),
                None => {}
            }
        }
        // ICU keeps names the time zone database dropped; every zone ICU lists is known here.
        assert_eq!(
            unknown,
            ["US/Pacific-New", "SystemV/AST4"],
            "zones ICU takes that this port does not know"
        );
    }

    /// `scripts/record-brief.mjs`: each arrival's answer and the file it leaves.
    #[test]
    fn arrivals_answer_and_save_as_the_original() {
        for (index, scenario) in cases()["scenarios"]
            .as_array()
            .expect("scenarios")
            .iter()
            .enumerate()
        {
            let folder = TempFolder::new("brief");
            let file = folder.path().join(BRIEF_FILE);
            if let Some(text) = scenario["file"].as_str() {
                std::fs::write(&file, text).expect("write the brief");
            }
            let host = jiff::tz::TimeZone::get(scenario["hostZone"].as_str().expect("zone"))
                .expect("a known zone");
            let mut brief = Brief::open(folder.path());
            for (step_index, step) in scenario["steps"]
                .as_array()
                .expect("steps")
                .iter()
                .enumerate()
            {
                let now = step["now"].as_f64().expect("now");
                let zone = step["zone"].as_str();
                let returned = brief
                    .active(now, zone, &host, || None)
                    .unwrap_or_else(|reason| {
                        panic!("scenario {index} step {step_index}: {reason}")
                    });
                assert_eq!(
                    json!({ "returned": returned }),
                    step["answer"],
                    "scenario {index} step {step_index}"
                );
                let saved = std::fs::read_to_string(&file).ok();
                assert_eq!(
                    saved.as_deref(),
                    step["saved"].as_str(),
                    "scenario {index} step {step_index}"
                );
            }
        }
    }

    /// `scripts/record-brief.mjs`: `cleanDisplayName`, and what a person-names.json holds.
    #[test]
    fn names_are_kept_as_the_original_keeps_them() {
        let cases = cases();
        for case in cases["names"].as_array().expect("names") {
            let raw = case["raw"].as_str().expect("raw");
            assert_eq!(
                json!(crate::person_names::clean_display_name(raw)),
                case["clean"],
                "{raw:?}"
            );
        }
        for case in cases["nameFiles"].as_array().expect("name files") {
            let text = case["text"].as_str().expect("text");
            let chosen = !crate::person_names::chosen_names(text).is_empty();
            assert_eq!(json!(chosen), case["chosen"], "{text:?}");
            if !chosen {
                assert_eq!(
                    json!(crate::person_names::cleared_text()),
                    case["cleared"],
                    "{text:?}"
                );
            }
        }
    }

    fn arrived(brief: &mut Brief, now: f64, zone: Option<&str>) -> Result<bool, String> {
        brief.active(now, zone, &jiff::tz::TimeZone::UTC, || None)
    }

    #[test]
    fn what_may_be_read_differently_is_refused_before_anything_changes() {
        const NOW: f64 = 1_790_000_000_000.0;
        // A brief that may be on: an arrival that would show it is refused, others are not.
        let folder = TempFolder::new("brief-on");
        let mut brief = Brief::open(folder.path());
        let refused = brief.active(NOW, None, &jiff::tz::TimeZone::UTC, || {
            Some("on".to_owned())
        });
        assert_eq!(refused, Err("on".to_owned()));
        assert!(!folder.path().join(BRIEF_FILE).exists());
        assert_eq!(arrived(&mut brief, NOW, None), Ok(false));
        let saved = std::fs::read_to_string(folder.path().join(BRIEF_FILE)).expect("saved");
        assert_eq!(
            brief.active(NOW + 1_000.0, None, &jiff::tz::TimeZone::UTC, || Some(
                "on".to_owned()
            )),
            Ok(false)
        );
        assert_eq!(
            std::fs::read_to_string(folder.path().join(BRIEF_FILE)).expect("saved"),
            saved
        );

        // A stored zone ICU may read differently: refused when the day is asked of it.
        for zone in ["SystemV/AST4", "posix/Asia/Seoul", "right/UTC", "Not/AZone"] {
            let folder = TempFolder::new("brief-zone");
            let text = format!(
                "{{\"version\":1,\"timeZone\":\"{zone}\",\"lastActiveAt\":{},\"important\":[],\"dismissed\":[],\"preps\":[]}}\n",
                NOW - 60_000.0
            );
            std::fs::write(folder.path().join(BRIEF_FILE), &text).expect("write");
            let mut brief = Brief::open(folder.path());
            assert!(arrived(&mut brief, NOW, None).is_err(), "{zone}");
            assert_eq!(
                std::fs::read_to_string(folder.path().join(BRIEF_FILE)).expect("kept"),
                text
            );
            // Not asked when the last arrival was a clock ahead.
            let ahead = text.replace(
                &format!("{}", NOW - 60_000.0),
                &format!("{}", NOW + 600_000.0),
            );
            std::fs::write(folder.path().join(BRIEF_FILE), ahead).expect("write");
            assert_eq!(
                arrived(&mut Brief::open(folder.path()), NOW, None),
                Ok(false)
            );
        }

        // Half a surrogate pair in a kept string is not written back as U+FFFD.
        let folder = TempFolder::new("brief-surrogate");
        let text = "{\"version\":1,\"language\":\"\\ud800\",\"important\":[],\"dismissed\":[],\"preps\":[]}";
        std::fs::write(folder.path().join(BRIEF_FILE), text).expect("write");
        assert!(arrived(&mut Brief::open(folder.path()), NOW, None).is_err());
        // A whole pair, or half of one in a key the brief drops, is read as the original reads it.
        let text = "{\"version\":1,\"language\":\"\\ud83d\\ude00\",\"x\":\"\\ud800\",\"important\":[],\"dismissed\":[],\"preps\":[]}";
        std::fs::write(folder.path().join(BRIEF_FILE), text).expect("write");
        assert_eq!(
            arrived(&mut Brief::open(folder.path()), NOW, None),
            Ok(false)
        );
        assert_eq!(
            std::fs::read_to_string(folder.path().join(BRIEF_FILE)).expect("saved"),
            format!(
                "{{\"version\":1,\"language\":\"\u{1F600}\",\"important\":[],\"dismissed\":[],\"preps\":[],\"lastActiveAt\":{}}}\n",
                NOW
            )
        );
    }
}
