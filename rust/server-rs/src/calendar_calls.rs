//! Calls scheduled on the calendar (`server/calendar-calls.ts`, feature F28): `calendar-calls.json`,
//! what a new or changed call must be, when each one is next due, and what a deleted bot leaves.
//!
//! A call is kept as the original keeps it: an insertion-ordered record whose keys are in the order
//! the original's object literals and `zod` give them, saved with `JSON.stringify({ version: 1, calls },
//! null, 2)` at mode 0600.
//!
//! Not ported: a call with two or more bots. When one is due the original opens a room for it
//! (`deliverCalendarCall`, `ensureCalendarCallRoom`), and rooms are not kept by this store. Such a call
//! is refused as not ported where it would be made, and a place that already holds one is left to the
//! original (`holds_room_calls`). A call with one bot opens nothing when it is due: its time is moved on.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use jiff::ToSpan;
use jiff::civil::Time;
use jiff::tz::TimeZone;
use serde_json::{Value, json};

use crate::js::{Obj, new_id, slice_utf16, stringify_pretty_raw, trim, truthy, utf16_len};
use crate::js_text::{number_value, to_string};

pub const CALENDAR_CALLS_FILE: &str = "calendar-calls.json";

const MAX_BOTS: usize = 100;
const MAX_ATTACHMENTS: usize = 50;
/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
/// The largest time a `Date` holds (`TimeClip`).
const MAX_DATE_MS: f64 = 8.64e15;

/// Why a call was not made or changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallRefusal {
    /// The original's thrown error, which its route answers with `400 { error }`.
    Invalid(String),
    /// What the request asks for is not ported.
    NotPorted(String),
}

impl From<String> for CallRefusal {
    fn from(error: String) -> Self {
        Self::Invalid(error)
    }
}

/// `CalendarCallManager`: the calls of one place.
#[derive(Debug)]
pub struct CalendarCalls {
    file: PathBuf,
    calls: Vec<Obj>,
}

/// What `cleanInput` keeps of a call's input.
struct Clean {
    name: String,
    description: String,
    bot_ids: Vec<String>,
    schedule: Obj,
    duration: Value,
    attachments: Vec<Value>,
}

/// A finite number (`z.number().finite()`): every JSON number is one.
fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64)
}

/// `z.number().int()`: a safe integer.
fn safe_integer(value: Option<&Value>) -> Option<f64> {
    number(value).filter(|n| n.fract() == 0.0 && n.abs() <= MAX_SAFE_INTEGER)
}

/// `/^([01]\d|2[0-3]):[0-5]\d$/`: the hour and minute of a daily call.
fn daily_time(time: &str) -> Option<(i8, i8)> {
    let b = time.as_bytes();
    if b.len() != 5
        || b[2] != b':'
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| i == 2 || c.is_ascii_digit())
    {
        return None;
    }
    let hour = (b[0] - b'0') * 10 + (b[1] - b'0');
    let minute = (b[3] - b'0') * 10 + (b[4] - b'0');
    (b[0] <= b'2' && hour <= 23 && b[3] <= b'5').then_some((hour as i8, minute as i8))
}

/// `scheduleSchema.safeParse(value)`: the parsed schedule, its keys in the schema's order and any
/// other key left out. Weekdays are as given.
fn parse_schedule(value: Option<&Value>) -> Option<Obj> {
    let schedule = value?.as_object()?;
    match schedule.get("type")?.as_str()? {
        "once" => {
            let at = number(schedule.get("at"))?;
            Some(crate::js::obj(
                json!({ "type": "once", "at": number_value(at) }),
            ))
        }
        "daily" => {
            let time = schedule.get("time")?.as_str()?;
            daily_time(time)?;
            let days = schedule.get("weekdays")?.as_array()?;
            if days.is_empty() || days.len() > 7 {
                return None;
            }
            let weekdays = days
                .iter()
                .map(|day| {
                    safe_integer(Some(day))
                        .filter(|d| (0.0..=6.0).contains(d))
                        .map(number_value)
                })
                .collect::<Option<Vec<Value>>>()?;
            Some(crate::js::obj(
                json!({ "type": "daily", "time": time, "weekdays": weekdays }),
            ))
        }
        _ => None,
    }
}

/// `cleanSchedule`: weekdays once each, in order.
fn clean_schedule(value: Option<&Value>) -> Result<Obj, String> {
    let mut schedule =
        parse_schedule(value).ok_or_else(|| "Choose a valid call schedule".to_owned())?;
    if let Some(Value::Array(days)) = schedule.get_mut("weekdays") {
        let mut seen: Vec<i64> = days.iter().filter_map(Value::as_i64).collect();
        seen.sort_unstable();
        seen.dedup();
        *days = seen.into_iter().map(Value::from).collect();
    }
    Ok(schedule)
}

/// A string `z.string().trim().min(1).max(max)` takes, trimmed.
fn trimmed(value: Option<&Value>, max: usize) -> Option<String> {
    let text = trim(value?.as_str()?);
    let length = utf16_len(text);
    (length >= 1 && length <= max).then(|| text.to_owned())
}

/// `attachmentSchema.safeParse(candidate)`: `{ id, name, path, size, kind }`.
fn parse_attachment(candidate: &Value) -> Option<Obj> {
    let attachment = candidate.as_object()?;
    let id = trimmed(attachment.get("id"), 200)?;
    let name = trimmed(attachment.get("name"), 255)?;
    let path = trimmed(attachment.get("path"), 4_096)?;
    let size = safe_integer(attachment.get("size")).filter(|size| *size >= 0.0)?;
    let kind = attachment.get("kind")?.as_str()?;
    if kind != "file" && kind != "image" {
        return None;
    }
    Some(crate::js::obj(json!({
        "id": id,
        "name": name,
        "path": path,
        "size": number_value(size),
        "kind": kind,
    })))
}

/// `cleanAttachments`.
fn clean_attachments(value: Option<&Value>) -> Result<Vec<Value>, String> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let candidates = value
        .as_array()
        .filter(|candidates| candidates.len() <= MAX_ATTACHMENTS)
        .ok_or_else(|| format!("Add no more than {MAX_ATTACHMENTS} attachments"))?;
    let mut ids = HashSet::new();
    let mut out = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let parsed = parse_attachment(candidate)
            .filter(|parsed| {
                [parsed.get("name"), parsed.get("path")]
                    .iter()
                    .all(|text| !text.and_then(Value::as_str).unwrap_or("").contains('\0'))
            })
            .ok_or_else(|| "Choose a valid attachment".to_owned())?;
        let id = parsed
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !ids.insert(id) {
            return Err("Each attachment must be unique".to_owned());
        }
        out.push(Value::Object(parsed));
    }
    Ok(out)
}

/// `String(value ?? "")`.
fn text_of(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(value) => to_string(value),
    }
}

/// `cleanInput(input, botExists)`.
fn clean_input(input: &Value, bot_exists: &dyn Fn(&str) -> bool) -> Result<Clean, String> {
    if input.is_null() {
        return Err("Cannot read properties of null (reading 'name')".to_owned());
    }
    let field = |key: &str| input.as_object().and_then(|input| input.get(key));
    let name = slice_utf16(trim(&text_of(field("name"))), 0, 120);
    let description = slice_utf16(trim(&text_of(field("description"))), 0, 20_000);
    if name.is_empty() {
        return Err("Give the call a title".to_owned());
    }
    let Some(Value::Array(asked)) = field("botIds") else {
        return Err("Add at least one bot".to_owned());
    };
    let mut bot_ids: Vec<String> = Vec::new();
    for id in asked {
        let id = trim(&text_of(Some(id))).to_owned();
        if !id.is_empty() && !bot_ids.contains(&id) {
            bot_ids.push(id);
        }
    }
    if bot_ids.is_empty() {
        return Err("Add at least one bot".to_owned());
    }
    if bot_ids.len() > MAX_BOTS {
        return Err(format!("Add no more than {MAX_BOTS} bots"));
    }
    if bot_ids.iter().any(|id| !bot_exists(id)) {
        return Err("One or more bots no longer exist".to_owned());
    }
    let duration = match field("durationMinutes") {
        None | Some(Value::Null) => Some(30.0),
        Some(value) => number(Some(value)).filter(|n| n.fract() == 0.0),
    };
    let Some(duration) = duration.filter(|d| (5.0..=240.0).contains(d)) else {
        return Err("Call duration must be between 5 and 240 minutes".to_owned());
    };
    let schedule = clean_schedule(field("schedule"))?;
    let attachments = clean_attachments(field("attachments"))?;
    Ok(Clean {
        name,
        description,
        bot_ids,
        schedule,
        duration: number_value(duration),
        attachments,
    })
}

/// `nextOccurrence` (`server/routine-schedules.ts:173-199`) of a daily schedule: the first time
/// after `after`, on one of its weekdays, at its hour and minute in this computer's time zone,
/// worked out as `Date`'s `setDate` and `setHours` work it out.
pub fn next_daily(schedule: &Obj, after: f64, time_zone: &TimeZone) -> Option<f64> {
    let (hour, minute) = daily_time(schedule.get("time")?.as_str()?)?;
    // `cleanDays`: whole numbers from 0 to 6, every day when there are none.
    let mut days = [false; 7];
    for day in schedule
        .get("weekdays")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(day) = safe_integer(Some(day)).filter(|d| (0.0..=6.0).contains(d)) {
            days[day as usize] = true;
        }
    }
    if !days.contains(&true) {
        days = [true; 7];
    }
    if !after.is_finite() || after.abs() > MAX_DATE_MS {
        return None;
    }
    let start = jiff::Timestamp::from_millisecond(after.trunc() as i64).ok()?;
    let local = start.to_zoned(time_zone.clone()).datetime();
    let at = Time::new(hour, minute, 0, 0).ok()?;
    for offset in 0..=8_i64 {
        let Ok(date) = local.date().checked_add(offset.days()) else {
            continue;
        };
        let Ok(moved) = time_zone
            .to_ambiguous_zoned(date.to_datetime(local.time()))
            .compatible()
        else {
            continue;
        };
        let Ok(set) = time_zone
            .to_ambiguous_zoned(moved.date().to_datetime(at))
            .compatible()
        else {
            continue;
        };
        let ms = set.timestamp().as_millisecond() as f64;
        if ms > after && days[set.weekday().to_sunday_zero_offset() as usize] {
            return Some(ms);
        }
    }
    None
}

/// `initialOccurrence`.
fn initial_occurrence(schedule: &Obj, now: f64, time_zone: &TimeZone) -> Value {
    if schedule.get("type").and_then(Value::as_str) == Some("once") {
        return schedule.get("at").cloned().unwrap_or(Value::Null);
    }
    next_daily(schedule, now, time_zone).map_or(Value::Null, number_value)
}

/// `callSchema.safeParse(candidate)`: the call with its keys in the schema's order, any other key left
/// out and each attachment's text trimmed.
fn parse_call(candidate: &Value) -> Option<Obj> {
    let call = candidate.as_object()?;
    let mut out = Obj::new();
    let id = call.get("id")?.as_str()?;
    if id.is_empty() {
        return None;
    }
    out.insert("id".into(), Value::from(id));
    out.insert("name".into(), Value::from(call.get("name")?.as_str()?));
    out.insert(
        "description".into(),
        Value::from(call.get("description")?.as_str()?),
    );
    let bot_ids = call.get("botIds")?.as_array()?;
    if bot_ids.is_empty()
        || bot_ids.len() > MAX_BOTS
        || !bot_ids
            .iter()
            .all(|id| id.as_str().is_some_and(|id| !id.is_empty()))
    {
        return None;
    }
    out.insert("botIds".into(), Value::Array(bot_ids.clone()));
    out.insert(
        "schedule".into(),
        Value::Object(parse_schedule(call.get("schedule"))?),
    );
    let duration =
        safe_integer(call.get("durationMinutes")).filter(|d| (5.0..=240.0).contains(d))?;
    out.insert("durationMinutes".into(), number_value(duration));
    let attachments = call.get("attachments")?.as_array()?;
    if attachments.len() > MAX_ATTACHMENTS {
        return None;
    }
    let attachments = attachments
        .iter()
        .map(|attachment| parse_attachment(attachment).map(Value::Object))
        .collect::<Option<Vec<Value>>>()?;
    out.insert("attachments".into(), Value::Array(attachments));
    if let Some(room) = call.get("roomId") {
        let room = room.as_str().filter(|room| !room.is_empty())?;
        out.insert("roomId".into(), Value::from(room));
    }
    if let Some(next) = call.get("nextRunAt") {
        match next {
            Value::Null => {
                out.insert("nextRunAt".into(), Value::Null);
            }
            _ => {
                let next = number(Some(next)).filter(|n| *n >= 0.0)?;
                out.insert("nextRunAt".into(), number_value(next));
            }
        }
    }
    for key in ["createdAt", "updatedAt"] {
        let at = number(call.get(key)).filter(|n| *n >= 0.0)?;
        out.insert(key.into(), number_value(at));
    }
    Some(out)
}

/// The calls a `calendar-calls.json` text holds, as the original's loader keeps them: `None` for a
/// file that is not JSON or not `{ version: 1, calls: [...] }`, and any call that is not valid left out.
fn parse_file(text: &str) -> Vec<Obj> {
    let Some(file) = serde_json::from_str::<Value>(text)
        .ok()
        .or_else(|| crate::js_text::json_parse(text))
    else {
        return Vec::new();
    };
    let Some(file) = file.as_object() else {
        return Vec::new();
    };
    if number(file.get("version")) != Some(1.0) {
        return Vec::new();
    }
    let Some(calls) = file.get("calls").and_then(Value::as_array) else {
        return Vec::new();
    };
    calls.iter().filter_map(parse_call).collect()
}

fn bot_count(call: &Obj) -> usize {
    call.get("botIds")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

/// Whether the place's `calendar-calls.json` holds a call with two or more bots: one opens a room when
/// it is due, which the Rust store does not keep.
pub fn holds_room_calls(data_dir: &Path) -> Result<bool, String> {
    match std::fs::read_to_string(data_dir.join(CALENDAR_CALLS_FILE)) {
        Ok(text) => Ok(parse_file(&text).iter().any(|call| bot_count(call) >= 2)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("{CALENDAR_CALLS_FILE} could not be read: {error}")),
    }
}

impl CalendarCalls {
    /// `new CalendarCallManager(...)`: reads the place's calls; one saved before calls had a next time
    /// is given one (a one-time call only when it is still to come) and the file is saved again.
    pub fn open(data_dir: &Path, now: f64, time_zone: &TimeZone) -> Self {
        let file = data_dir.join(CALENDAR_CALLS_FILE);
        let calls = std::fs::read_to_string(&file)
            .map(|text| parse_file(&text))
            .unwrap_or_default();
        let mut migrated = false;
        let calls = calls
            .into_iter()
            .map(|mut call| {
                if !call.contains_key("nextRunAt") {
                    migrated = true;
                    let schedule = call
                        .get("schedule")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let next = if schedule.get("type").and_then(Value::as_str) == Some("once") {
                        number(schedule.get("at"))
                            .filter(|at| *at > now)
                            .map_or(Value::Null, number_value)
                    } else {
                        next_daily(&schedule, now, time_zone).map_or(Value::Null, number_value)
                    };
                    call.insert("nextRunAt".into(), next);
                }
                call
            })
            .collect();
        let manager = Self { file, calls };
        if migrated && let Err(error) = manager.save() {
            eprintln!("calendar calls: could not persist schedule migration {error}");
        }
        manager
    }

    /// `list()`.
    pub fn list(&self) -> Vec<Value> {
        self.calls.iter().cloned().map(Value::Object).collect()
    }

    /// `get(id)`.
    pub fn get(&self, id: &str) -> Option<&Obj> {
        self.calls
            .iter()
            .find(|call| call.get("id").and_then(Value::as_str) == Some(id))
    }

    /// The earliest time a call is due, if any is (the due timer's `next()`).
    pub fn next_due(&self) -> Option<f64> {
        self.calls
            .iter()
            .filter_map(|call| number(call.get("nextRunAt")))
            .reduce(f64::min)
    }

    /// `create(input)`.
    pub fn create(
        &mut self,
        input: &Value,
        bot_exists: &dyn Fn(&str) -> bool,
        now: f64,
        time_zone: &TimeZone,
    ) -> Result<Obj, CallRefusal> {
        let clean = clean_input(input, bot_exists)?;
        if clean.bot_ids.len() >= 2 {
            return Err(CallRefusal::NotPorted(
                "a scheduled call with two or more bots, which opens a room when it is due"
                    .to_owned(),
            ));
        }
        let mut call = Obj::new();
        call.insert("id".into(), Value::from(new_id()));
        let next = initial_occurrence(&clean.schedule, now, time_zone);
        insert_clean(&mut call, clean);
        call.insert("nextRunAt".into(), next);
        call.insert("createdAt".into(), number_value(now));
        call.insert("updatedAt".into(), number_value(now));
        self.commit(|calls| calls.push(call.clone()))?;
        Ok(call)
    }

    /// `update(id, patch)`.
    pub fn update(
        &mut self,
        id: &str,
        patch: &Value,
        bot_exists: &dyn Fn(&str) -> bool,
        now: f64,
        time_zone: &TimeZone,
    ) -> Result<Obj, CallRefusal> {
        let Some(index) = self
            .calls
            .iter()
            .position(|call| call.get("id").and_then(Value::as_str) == Some(id))
        else {
            return Err(CallRefusal::Invalid("Call not found".to_owned()));
        };
        if patch.is_null() {
            return Err(CallRefusal::Invalid(
                "Cannot read properties of null (reading 'name')".to_owned(),
            ));
        }
        let previous = self.calls[index].clone();
        let asked = |key: &str| {
            patch
                .as_object()
                .and_then(|patch| patch.get(key))
                .filter(|value| !value.is_null())
        };
        let mut merged = Obj::new();
        for key in [
            "name",
            "description",
            "botIds",
            "schedule",
            "durationMinutes",
            "attachments",
        ] {
            if let Some(value) = asked(key).or_else(|| previous.get(key)) {
                merged.insert(key.into(), value.clone());
            }
        }
        let clean = clean_input(&Value::Object(merged), bot_exists)?;
        if clean.bot_ids.len() >= 2 {
            return Err(CallRefusal::NotPorted(
                "a scheduled call with two or more bots, which opens a room when it is due"
                    .to_owned(),
            ));
        }
        let previous_bots: Vec<&str> = previous
            .get("botIds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let same_roster = clean.bot_ids.len() == previous_bots.len()
            && previous_bots
                .iter()
                .all(|id| clean.bot_ids.iter().any(|kept| kept == id));
        let room = if truthy(asked("botIds")) && !same_roster {
            None
        } else {
            previous.get("roomId").cloned()
        };
        let next = initial_occurrence(&clean.schedule, now, time_zone);
        let mut call = Obj::new();
        call.insert(
            "id".into(),
            previous.get("id").cloned().unwrap_or(Value::Null),
        );
        insert_clean(&mut call, clean);
        if let Some(room) = room {
            call.insert("roomId".into(), room);
        }
        call.insert("nextRunAt".into(), next);
        call.insert(
            "createdAt".into(),
            previous.get("createdAt").cloned().unwrap_or(Value::Null),
        );
        call.insert("updatedAt".into(), number_value(now));
        self.commit(|calls| calls[index] = call.clone())?;
        Ok(call)
    }

    /// `remove(id)`.
    pub fn remove(&mut self, id: &str) -> Result<bool, String> {
        let Some(index) = self
            .calls
            .iter()
            .position(|call| call.get("id").and_then(Value::as_str) == Some(id))
        else {
            return Ok(false);
        };
        self.commit(|calls| {
            calls.remove(index);
        })?;
        Ok(true)
    }

    /// `removeBot(botId)`: the bot leaves every call it is in, and a call left with no bot goes.
    pub fn remove_bot(&mut self, bot_id: &str, now: f64) -> Result<usize, String> {
        let holds = |call: &Obj| {
            call.get("botIds")
                .and_then(Value::as_array)
                .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(bot_id)))
        };
        let affected = self.calls.iter().filter(|call| holds(call)).count();
        if affected == 0 {
            return Ok(0);
        }
        self.commit(|calls| {
            *calls = std::mem::take(calls)
                .into_iter()
                .filter_map(|mut call| {
                    if !holds(&call) {
                        return Some(call);
                    }
                    let kept: Vec<Value> = call
                        .get("botIds")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter(|id| id.as_str() != Some(bot_id))
                        .cloned()
                        .collect();
                    if kept.is_empty() {
                        return None;
                    }
                    call.insert("botIds".into(), Value::Array(kept));
                    call.insert("updatedAt".into(), number_value(now));
                    Some(call)
                })
                .collect();
        })?;
        Ok(affected)
    }

    /// `tick()`: every call that is due moves on to its next time (none for a one-time call). A call with
    /// one bot opens nothing when it is due; one with more is never held here.
    pub fn tick(&mut self, now: f64, time_zone: &TimeZone) -> Result<(), String> {
        for index in 0..self.calls.len() {
            let call = &self.calls[index];
            let Some(scheduled) = number(call.get("nextRunAt")) else {
                continue;
            };
            if scheduled > now {
                continue;
            }
            if bot_count(call) >= 2 {
                eprintln!(
                    "calendar call {}: a call with two or more bots is not ported",
                    call.get("id").and_then(Value::as_str).unwrap_or("")
                );
                continue;
            }
            let schedule = call
                .get("schedule")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let next = if schedule.get("type").and_then(Value::as_str) == Some("once") {
                Value::Null
            } else {
                next_daily(&schedule, now.max(scheduled), time_zone)
                    .map_or(Value::Null, number_value)
            };
            self.calls[index].insert("nextRunAt".into(), next);
            self.save()?;
        }
        Ok(())
    }

    /// `commit(mutate)`: the change is kept only when it was saved.
    fn commit(&mut self, mutate: impl FnOnce(&mut Vec<Obj>)) -> Result<(), String> {
        let before = self.calls.clone();
        mutate(&mut self.calls);
        if let Err(error) = self.save() {
            self.calls = before;
            return Err(error);
        }
        Ok(())
    }

    /// `save()`.
    fn save(&self) -> Result<(), String> {
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        }
        let file = json!({
            "version": 1,
            "calls": self.list(),
        });
        crate::store::write_atomic(&self.file, &stringify_pretty_raw(&file))
    }
}

/// `{ ...clean }` in `cleanInput`'s order.
fn insert_clean(call: &mut Obj, clean: Clean) {
    call.insert("name".into(), Value::from(clean.name));
    call.insert("description".into(), Value::from(clean.description));
    call.insert(
        "botIds".into(),
        Value::Array(clean.bot_ids.into_iter().map(Value::from).collect()),
    );
    call.insert("schedule".into(), Value::Object(clean.schedule));
    call.insert("durationMinutes".into(), clean.duration);
    call.insert("attachments".into(), Value::Array(clean.attachments));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("orb-calendar-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("a folder");
        dir
    }

    fn utc() -> TimeZone {
        TimeZone::UTC
    }

    #[test]
    fn daily_times_follow_set_hours_in_the_zone() {
        let schedule = crate::js::obj(json!({ "type": "daily", "time": "09:30", "weekdays": [1] }));
        // 2026-12-03 (a Thursday) 12:00 UTC: next Monday 2026-12-07 09:30 UTC.
        let after = 1_796_385_600_000.0;
        assert_eq!(
            next_daily(&schedule, after, &utc()),
            Some(1_796_635_800_000.0)
        );
        let every = crate::js::obj(
            json!({ "type": "daily", "time": "13:00", "weekdays": [0, 1, 2, 3, 4, 5, 6] }),
        );
        assert_eq!(next_daily(&every, after, &utc()), Some(after + 3_600_000.0));
        assert_eq!(next_daily(&every, 9.0e15, &utc()), None);
    }

    #[test]
    fn a_gap_moves_the_time_forward_as_set_hours_does() {
        let zone = TimeZone::get("America/New_York").expect("zone");
        // 2026-03-08 02:30 does not exist in New York: Date makes it 03:30 EDT (07:30 UTC).
        let schedule = crate::js::obj(json!({ "type": "daily", "time": "02:30", "weekdays": [0] }));
        let after = 1_772_917_200_000.0; // 2026-03-07 21:00 UTC
        assert_eq!(
            next_daily(&schedule, after, &zone),
            Some(1_772_955_000_000.0)
        );
    }

    #[test]
    fn input_is_cleaned_in_the_original_order() {
        let exists = |id: &str| id == "b1";
        let refused = |input: Value| clean_input(&input, &exists).err().unwrap_or_default();
        assert_eq!(
            refused(Value::Null),
            "Cannot read properties of null (reading 'name')"
        );
        assert_eq!(refused(json!({})), "Give the call a title");
        assert_eq!(refused(json!({ "name": "x" })), "Add at least one bot");
        assert_eq!(
            refused(json!({ "name": "x", "botIds": [" ", null] })),
            "Add at least one bot"
        );
        assert_eq!(
            refused(json!({ "name": "x", "botIds": ["b2"] })),
            "One or more bots no longer exist"
        );
        assert_eq!(
            refused(json!({ "name": "x", "botIds": ["b1"], "durationMinutes": 4 })),
            "Call duration must be between 5 and 240 minutes"
        );
        assert_eq!(
            refused(
                json!({ "name": "x", "botIds": ["b1"], "schedule": { "type": "daily", "time": "24:00", "weekdays": [1] } })
            ),
            "Choose a valid call schedule"
        );
        assert_eq!(
            refused(
                json!({ "name": "x", "botIds": ["b1"], "schedule": { "type": "once", "at": 1 }, "attachments": "a" })
            ),
            "Add no more than 50 attachments"
        );
        let attachment =
            json!({ "id": " a ", "name": "n", "path": "p", "size": 1, "kind": "file" });
        assert_eq!(
            refused(
                json!({ "name": "x", "botIds": ["b1"], "schedule": { "type": "once", "at": 1 }, "attachments": [attachment, { "id": "a", "name": "m", "path": "q", "size": 2, "kind": "image" }] })
            ),
            "Each attachment must be unique"
        );
    }

    #[test]
    fn calls_are_saved_in_the_original_shape_and_reloaded() {
        let dir = place();
        let mut calls = CalendarCalls::open(&dir, 1_000.0, &utc());
        let input = json!({
            "name": "  Standup ",
            "botIds": ["b1", "b1"],
            "schedule": { "at": 5_000, "type": "once", "extra": 1 },
            "attachments": [{ "kind": "file", "id": " a ", "name": "n", "path": "p", "size": 1 }],
        });
        let call = calls
            .create(&input, &|_| true, 2_000.0, &utc())
            .expect("made");
        let keys: Vec<&str> = call.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "id",
                "name",
                "description",
                "botIds",
                "schedule",
                "durationMinutes",
                "attachments",
                "nextRunAt",
                "createdAt",
                "updatedAt"
            ]
        );
        assert_eq!(call["schedule"], json!({ "type": "once", "at": 5_000 }));
        assert_eq!(
            call["attachments"],
            json!([{ "id": "a", "name": "n", "path": "p", "size": 1, "kind": "file" }])
        );
        let text = std::fs::read_to_string(dir.join(CALENDAR_CALLS_FILE)).expect("saved");
        assert!(text.starts_with("{\n  \"version\": 1,\n  \"calls\": [\n    {\n      \"id\": "));
        calls.tick(6_000.0, &utc()).expect("ticked");
        assert_eq!(calls.list()[0]["nextRunAt"], Value::Null);
        let reopened = CalendarCalls::open(&dir, 7_000.0, &utc());
        assert_eq!(reopened.list(), calls.list());
        assert_eq!(calls.remove_bot("b1", 8_000.0), Ok(1));
        assert!(calls.list().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_call_without_a_next_time_gets_one_at_the_end() {
        let dir = place();
        std::fs::write(
            dir.join(CALENDAR_CALLS_FILE),
            r#"{"version":1,"calls":[{"id":"c","name":"n","description":"","botIds":["b"],"schedule":{"type":"once","at":50},"durationMinutes":30,"attachments":[],"createdAt":1,"updatedAt":2},{"id":"bad"}]}"#,
        )
        .expect("written");
        let calls = CalendarCalls::open(&dir, 10.0, &utc());
        let call = &calls.list()[0];
        assert_eq!(
            call.as_object()
                .and_then(|c| c.keys().next_back())
                .map(String::as_str),
            Some("nextRunAt")
        );
        assert_eq!(call["nextRunAt"], json!(50));
        assert_eq!(calls.list().len(), 1);
        assert_eq!(holds_room_calls(&dir), Ok(false));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn recorded() -> Value {
        serde_json::from_str(include_str!("../tests/data/calendar-calls-cases.json"))
            .expect("recorded cases")
    }

    #[test]
    fn recorded_next_times_replay() {
        let cases = recorded();
        let cases = cases["next"].as_array().expect("next");
        assert!(cases.len() > 1000);
        for case in cases {
            let zone = case["timeZone"].as_str().expect("zone");
            let time_zone = TimeZone::get(zone).expect("a known zone");
            let schedule = crate::js::obj(case["schedule"].clone());
            let after = case["after"].as_f64().expect("after");
            assert_eq!(
                next_daily(&schedule, after, &time_zone),
                case["next"].as_f64(),
                "{case}"
            );
        }
    }

    /// Created ids written as the recorder writes them: `<created N>`, in order of appearance.
    fn masked(text: &str, created: &mut Vec<String>) -> String {
        let id = regex::Regex::new(
            "[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}",
        )
        .expect("pattern");
        id.replace_all(text, |found: &regex::Captures<'_>| {
            let id = found[0].to_owned();
            let at = created
                .iter()
                .position(|seen| *seen == id)
                .unwrap_or_else(|| {
                    created.push(id);
                    created.len() - 1
                });
            format!("<created {}>", at + 1)
        })
        .into_owned()
    }

    #[test]
    fn recorded_scenarios_replay() {
        let cases = recorded();
        for scenario in cases["scenarios"].as_array().expect("scenarios") {
            let zone = scenario["timeZone"].as_str().expect("zone");
            let time_zone = TimeZone::get(zone).expect("a known zone");
            let dir = place();
            let file = dir.join(CALENDAR_CALLS_FILE);
            match &scenario["file"] {
                Value::Null => {}
                Value::String(text) => std::fs::write(&file, text).expect("written"),
                value => std::fs::write(&file, serde_json::to_string_pretty(value).expect("text"))
                    .expect("written"),
            }
            let exists = |id: &str| ["b1", "b2", "b3"].contains(&id);
            let mut created = Vec::new();
            let mut calls: Option<CalendarCalls> = None;
            let mut now = 0.0;
            for step in scenario["steps"].as_array().expect("steps") {
                if let Some(at) = step["now"].as_f64() {
                    now = at;
                }
                let refused = |refusal: CallRefusal| match refusal {
                    CallRefusal::Invalid(error) => json!({ "error": error }),
                    CallRefusal::NotPorted(what) => panic!("not ported: {what}"),
                };
                let answer = match step["op"].as_str().expect("op") {
                    "open" | "reopen" => {
                        let opened = CalendarCalls::open(&dir, now, &time_zone);
                        let list = opened.list();
                        calls = Some(opened);
                        json!({ "value": list })
                    }
                    op => {
                        let calls = calls.as_mut().expect("opened");
                        match op {
                            "create" => calls
                                .create(&step["input"], &exists, now, &time_zone)
                                .map_or_else(refused, |call| json!({ "value": call })),
                            "update" => calls
                                .update(
                                    step["id"].as_str().expect("id"),
                                    &step["patch"],
                                    &exists,
                                    now,
                                    &time_zone,
                                )
                                .map_or_else(refused, |call| json!({ "value": call })),
                            "remove" => json!({
                                "value": calls.remove(step["id"].as_str().expect("id")).expect("saved")
                            }),
                            "removeBot" => json!({
                                "value": calls
                                    .remove_bot(step["botId"].as_str().expect("bot"), now)
                                    .expect("saved")
                            }),
                            "list" => json!({ "value": calls.list() }),
                            "tick" => {
                                calls.tick(now, &time_zone).expect("ticked");
                                json!({ "value": calls.list() })
                            }
                            other => panic!("unknown step {other}"),
                        }
                    }
                };
                let answer: Value =
                    serde_json::from_str(&masked(&answer.to_string(), &mut created))
                        .expect("masked");
                assert_eq!(answer, step["answer"], "{zone}: {step}");
            }
            let saved = std::fs::read_to_string(&file)
                .ok()
                .map(|text| masked(&text, &mut created));
            assert_eq!(
                saved.as_deref(),
                scenario["saved"].as_str(),
                "{zone}: saved file"
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
