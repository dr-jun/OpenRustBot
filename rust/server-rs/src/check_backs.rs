//! Check-backs (`server/host/check-backs.ts`, K169): the records in `<dataDir>/check-backs.json`
//! and the Cancel on a check-back's line (`POST /api/check-backs/{id}/cancel`).
//!
//! The original starts a check-back's turn when its time comes, on a timer this port does not run,
//! and closes at start one that was starting when the server stopped. While any record is due or
//! was starting, which ones are still there depends on that timer, so the route answers `NotPorted`
//! for a check-back that is there; one that is not there is not there either way.
//!
//! The line a cancel rewrites says "Check-back cancelled": the server's own lines are English in
//! every place this port opens (`Settings::load`).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::js::{self, Obj, get, get_str};
use crate::webhooks::schema::{Reader, int, number, string};

/// `CHECK_BACK_FILE`.
pub const CHECK_BACK_FILE: &str = "check-backs.json";
const NOTE_MAX: usize = 1_000;
const CONDITION_MAX: usize = 500;
const REQUEST_QUOTE_MAX: usize = 400;

fn text_between(value: Option<&Value>, min: usize, max: usize) -> Option<Value> {
    let text = string(value).ok()?;
    let length = js::utf16_len(text);
    (min..=max)
        .contains(&length)
        .then(|| Value::String(text.to_owned()))
}

fn id(value: Option<&Value>) -> Option<Value> {
    text_between(value, 1, 200)
}

fn plain_number(value: Option<&Value>) -> Option<Value> {
    number(value).ok().map(crate::js_text::number_value)
}

/// `workOriginSchema` (`server/peer-provenance.ts:15-18`).
fn origin(value: Option<&Value>) -> Option<Value> {
    let value = value?;
    let mut read = Reader::new(value)?;
    match value.get("kind").and_then(Value::as_str) {
        Some("user") => {
            read.take("kind", |v| v.cloned())?;
            read.take("request", |v| text_between(v, 1, REQUEST_QUOTE_MAX))?;
            read.maybe("person", |v| {
                let text = string(v).ok()?;
                let rest = text.strip_prefix("p_")?;
                (rest.len() == 22
                    && rest
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
                .then(|| Value::String(text.to_owned()))
            })?;
            read.maybe("lends", |v| {
                (v == Some(&Value::Bool(true))).then_some(Value::Bool(true))
            })?;
        }
        Some("outside") => {
            read.take("kind", |v| v.cloned())?;
        }
        _ => return None,
    }
    Some(read.done())
}

/// `recordSchema` (`server/host/check-backs.ts:31-41`).
fn record(value: &Value) -> Option<Obj> {
    let mut read = Reader::new(value)?;
    read.take("id", id)?;
    read.take("botId", id)?;
    read.take("threadId", id)?;
    read.take("note", |v| text_between(v, 1, NOTE_MAX))?;
    read.maybe("condition", |v| text_between(v, 0, CONDITION_MAX))?;
    read.take("dueAt", plain_number)?;
    read.take("createdAt", plain_number)?;
    read.take("zone", |v| text_between(v, 0, 100))?;
    read.take("origin", origin)?;
    read.maybe("lineMessageId", id)?;
    read.maybe("startingAt", plain_number)?;
    read.maybe("tries", |v| {
        int(v, None, None).ok().map(crate::js_text::number_value)
    })?;
    Some(js::obj(read.done()))
}

/// What a cancel came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cancel {
    /// `{ ok: true }`.
    Cancelled,
    /// `409 That check-back already started.`
    Started,
}

pub struct CheckBacks {
    file: PathBuf,
    records: Vec<Obj>,
}

impl CheckBacks {
    /// `load()`: the records that read, the others dropped; nothing when the file does not read.
    pub fn open(data_dir: &Path) -> Self {
        let file = data_dir.join(CHECK_BACK_FILE);
        let records = std::fs::read(&file)
            .ok()
            .and_then(|bytes| crate::js_text::json_parse(&String::from_utf8_lossy(&bytes)))
            .and_then(|parsed| {
                let file = parsed.as_object()?;
                if number(file.get("version")).ok()? != 1.0 {
                    return None;
                }
                let list = file.get("checkBacks")?.as_array()?;
                Some(list.iter().filter_map(record).collect())
            })
            .unwrap_or_default();
        Self { file, records }
    }

    /// `get(id)`.
    pub fn get(&self, id: &str) -> Option<&Obj> {
        self.records
            .iter()
            .find(|record| get_str(record, "id") == Some(id))
    }

    /// Whether the original's timer would have acted by `now`: a record whose time came, or one
    /// that was starting.
    pub fn timer_acts(&self, now: i64) -> bool {
        self.records.iter().any(|record| {
            get(record, "startingAt").is_some()
                || get(record, "dueAt")
                    .and_then(Value::as_f64)
                    .is_none_or(|due| due <= now as f64)
        })
    }

    fn save(&self) -> Result<(), String> {
        let file = json!({
            "version": 1,
            "checkBacks": Value::Array(self.records.iter().cloned().map(Value::Object).collect()),
        });
        let dir = self.file.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        crate::store::write_atomic(&self.file, &js::stringify_pretty(&file))
    }

    /// `cancel(id)` and its line: the record goes, then its line says it was cancelled.
    pub fn cancel(&mut self, id: &str, store: &mut crate::store::Store) -> Result<Cancel, String> {
        let Some(at) = self.records.iter().position(|record| {
            get_str(record, "id") == Some(id) && get(record, "startingAt").is_none()
        }) else {
            return Ok(Cancel::Started);
        };
        let before = self.records.clone();
        let record = self.records.remove(at);
        if let Err(error) = self.save() {
            self.records = before;
            return Err(error);
        }
        draw_cancelled_line(&record, store);
        Ok(Cancel::Cancelled)
    }
}

/// `drawLine(record, lineOf(record, "cancelled"))` through `writeCheckBackLine`
/// (`server/host/check-back-host.ts:17-36`): the line is rewritten when it is still there.
fn draw_cancelled_line(record: &Obj, store: &mut crate::store::Store) {
    let due = get(record, "dueAt")
        .and_then(Value::as_f64)
        .unwrap_or(f64::NAN);
    let zone = get_str(record, "zone").unwrap_or("");
    // `wallClockLabel(dueAt, zone)` is worked out first and throws for a zone `Intl` does not
    // take or a time no `Date` holds; the original logs that and draws nothing.
    if !crate::js_text::is_time_zone(zone) || due.is_nan() || due.abs() > 8.64e15 {
        eprintln!(
            "check-back {}: could not draw its line",
            get_str(record, "id").unwrap_or("")
        );
        return;
    }
    let Some(message_id) = get_str(record, "lineMessageId") else {
        return;
    };
    let thread_id = get_str(record, "threadId").unwrap_or("");
    let there = store.messages_for(thread_id).is_ok_and(|messages| {
        messages
            .iter()
            .any(|message| get_str(message, "id") == Some(message_id))
    });
    if !there {
        return;
    }
    let mut line = Obj::new();
    line.insert(
        "id".into(),
        record.get("id").cloned().unwrap_or(Value::Null),
    );
    line.insert(
        "dueAt".into(),
        record.get("dueAt").cloned().unwrap_or(Value::Null),
    );
    line.insert("status".into(), Value::String("cancelled".to_owned()));
    line.insert(
        "note".into(),
        record.get("note").cloned().unwrap_or(Value::Null),
    );
    let patch = js::obj(json!({
        "tool": { "name": "Check-back cancelled", "ok": true },
        "checkBack": Value::Object(line),
    }));
    if let Err(error) = store.patch_message(thread_id, message_id, patch) {
        eprintln!(
            "check-back {}: could not draw its line: {error}",
            get_str(record, "id").unwrap_or("")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_read_leniently_in_schema_order() {
        let dir = std::env::temp_dir().join(format!("orb-check-backs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(CHECK_BACK_FILE),
            r#"{"version":1,"checkBacks":[
              {"zone":"UTC","origin":{"kind":"outside","x":1},"createdAt":1,"dueAt":2,"note":"n","threadId":"t","botId":"b","id":"c1","extra":true},
              {"id":"bad"}
            ]}"#,
        )
        .unwrap();
        let checks = CheckBacks::open(&dir);
        let record = checks.get("c1").unwrap();
        let keys: Vec<&str> = record.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "id",
                "botId",
                "threadId",
                "note",
                "dueAt",
                "createdAt",
                "zone",
                "origin"
            ]
        );
        assert_eq!(record["origin"], json!({ "kind": "outside" }));
        assert!(checks.get("bad").is_none());
        assert!(checks.timer_acts(5));
        assert!(!checks.timer_acts(1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
