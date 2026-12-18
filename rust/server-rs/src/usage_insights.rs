//! `server/usage-insights.ts` (F32): a period's usage in a person's own time zone, beside the
//! period of the same length before it, by hour or day, weekday and hour, model, bot, engine,
//! person, routine and department.
//!
//! A time zone is taken as the original's `Intl` takes it: one of the names ICU knows, in any
//! case, resolved to ICU's own name for it (`data/icu-zones.json`, recorded from the original's
//! Node by `scripts/record-usage-zones.mjs`), or an offset (`+05:30`, `-0800`, `+05`). The local
//! day, weekday and hour of a moment are read from this computer's time zone database (jiff).
//!
//! Not ported:
//! - a zone ICU knows and this computer's database does not (`SystemV/AST4` and its like);
//! - a period that reaches before the year 1001 or after 9998, where `Intl` writes years and
//!   `toISOString` days in forms this port does not;
//! - the rules of a zone that changed between the original's time zone database (2026e) and this
//!   computer's: a local hour in such a zone in such a period may read differently.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::{Map, Value, json};

use crate::js::{iso, utf16_len};
use crate::js_date::{self, Parsed};
use crate::js_text::number_value;
use crate::usage_ledger::{GroupBy, Range, Row, order_of, usage_group_of};

const DAY_MS: i64 = 86_400_000;

fn zones() -> &'static HashMap<String, String> {
    static ZONES: OnceLock<HashMap<String, String>> = OnceLock::new();
    ZONES.get_or_init(|| {
        let recorded: Value = serde_json::from_str(include_str!("../data/icu-zones.json"))
            .expect("data/icu-zones.json is JSON");
        recorded
            .get("zones")
            .and_then(Value::as_object)
            .map(|zones| {
                zones
                    .iter()
                    .filter_map(|(name, resolved)| {
                        resolved.as_str().map(|r| (name.clone(), r.to_owned()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// A zone as `Intl` resolved it, and the zone to read local times in.
#[derive(Debug, Clone)]
pub struct Zone {
    pub name: String,
    pub tz: jiff::tz::TimeZone,
}

/// An offset as `Intl` takes one: a sign (`+`, `-` or U+2212), two digits of hours up to 23, and
/// two of minutes up to 59 with or without a colon, or none. Its resolved name and seconds.
fn offset(zone: &str) -> Option<(String, i32)> {
    let (negative, rest) = if let Some(rest) = zone.strip_prefix('+') {
        (false, rest)
    } else {
        let rest = zone
            .strip_prefix('-')
            .or_else(|| zone.strip_prefix('\u{2212}'))?;
        (true, rest)
    };
    let bytes = rest.as_bytes();
    let two = |digits: &[u8]| -> Option<i32> {
        (digits.len() == 2 && digits.iter().all(u8::is_ascii_digit))
            .then(|| i32::from(digits[0] - b'0') * 10 + i32::from(digits[1] - b'0'))
    };
    let (hours, minutes) = match bytes.len() {
        2 => (two(bytes)?, 0),
        4 => (two(&bytes[..2])?, two(&bytes[2..])?),
        5 if bytes[2] == b':' => (two(&bytes[..2])?, two(&bytes[3..])?),
        _ => return None,
    };
    if hours > 23 || minutes > 59 {
        return None;
    }
    let seconds = (hours * 3600 + minutes * 60) * if negative { -1 } else { 1 };
    let sign = if negative && seconds != 0 { '-' } else { '+' };
    Some((format!("{sign}{hours:02}:{minutes:02}"), seconds))
}

/// `validTimeZone(zone)`: the zone, `Ok(None)` where the original refuses it, or `Err` where it
/// takes it and this port cannot read times in it.
pub fn valid_time_zone(zone: &str) -> Result<Option<Zone>, String> {
    if zone.is_empty() || utf16_len(zone) > 64 {
        return Ok(None);
    }
    if let Some((name, seconds)) = offset(zone) {
        let offset = jiff::tz::Offset::from_seconds(seconds).map_err(|error| error.to_string())?;
        return Ok(Some(Zone {
            name,
            tz: jiff::tz::TimeZone::fixed(offset),
        }));
    }
    if !zone.is_ascii() {
        return Ok(None);
    }
    let Some(name) = zones().get(&zone.to_ascii_lowercase()) else {
        return Ok(None);
    };
    // ICU's `UTC` is the database's `Etc/UTC`.
    let lookup = if name == "UTC" {
        "Etc/UTC"
    } else {
        name.as_str()
    };
    match jiff::tz::TimeZone::get(lookup) {
        Ok(tz) => Ok(Some(Zone {
            name: name.clone(),
            tz,
        })),
        Err(_) => Err(format!(
            "the time zone {name}, which ICU knows and this computer's time zone database does not"
        )),
    }
}

/// `LocalTime`: the local day as `Intl` writes it (`YYYY-MM-DD`, the year unpadded), the weekday
/// (Sunday 0) and the hour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTime {
    pub day: String,
    pub weekday: usize,
    pub hour: usize,
}

/// `localClock(timeZone)(at)`. `Err` for a moment whose year `Intl` writes with an era.
pub fn local_time(zone: &Zone, at: f64) -> Result<LocalTime, String> {
    let ms = at.trunc() as i64;
    let local = jiff::Timestamp::from_millisecond(ms)
        .map_err(|_| "a time this port cannot hold".to_owned())?
        .to_zoned(zone.tz.clone());
    if local.year() < 1 {
        return Err("a time before the year 1, which Intl writes with an era".to_owned());
    }
    Ok(LocalTime {
        day: format!("{}-{:02}-{:02}", local.year(), local.month(), local.day()),
        weekday: local.weekday().to_sunday_zero_offset() as usize,
        hour: local.hour() as usize,
    })
}

/// `Date.parse(`${day}T00:00:00Z`)` of a day `YYYY-MM-DD`.
fn day_start(day: &str) -> Result<i64, String> {
    match js_date::parse(&format!("{day}T00:00:00Z")) {
        Parsed::Ms(ms) => Ok(ms as i64),
        _ => Err(format!("a day this port does not read: {day}")),
    }
}

/// `daysBetween(from, to)`: every UTC day from one to the other, inclusive.
pub fn days_between(from: &str, to: &str) -> Result<Vec<String>, String> {
    let (start, end) = (day_start(from)?, day_start(to)?);
    let mut days = Vec::new();
    let mut at = start;
    while at <= end {
        days.push(iso(at)[..10].to_owned());
        at += DAY_MS;
    }
    Ok(days)
}

/// `shiftDay(day, by)`.
fn shift_day(day: &str, by: i64) -> Result<String, String> {
    Ok(iso(day_start(day)? + by * DAY_MS)[..10].to_owned())
}

/// The first and last years a period's days may have here.
const YEARS: std::ops::RangeInclusive<i64> = 1001..=9998;

/// `insightReadRange(from, to)`: the period and the one of its length before it, a day more on
/// each side for any time zone.
pub fn insight_read_range(from: &str, to: &str) -> Result<Range, String> {
    let years = |day: &str| day.get(..4).and_then(|year| year.parse::<i64>().ok());
    if !years(from).is_some_and(|year| YEARS.contains(&year))
        || !years(to).is_some_and(|year| YEARS.contains(&year))
    {
        return Err("a period before the year 1001 or after 9998".to_owned());
    }
    let length = days_between(from, to)?.len() as i64;
    let first = shift_day(from, -length - 1)?;
    let last = shift_day(to, 1)?;
    let to_ms = match js_date::parse(&format!("{last}T23:59:59.999Z")) {
        Parsed::Ms(ms) => ms as i64,
        _ => return Err(format!("a day this port does not read: {last}")),
    };
    Ok(Range {
        from: day_start(&first)?,
        to: to_ms,
    })
}

/// `count(value)`.
fn count(value: Option<&Value>) -> f64 {
    match value.and_then(Value::as_f64) {
        Some(n) if n.is_finite() => n.trunc().max(0.0),
        _ => 0.0,
    }
}

/// `price(value)`.
fn price(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)
}

fn fresh_input(row: &Map<String, Value>) -> f64 {
    let input = count(row.get("input"));
    (input - count(row.get("cachedInput")).min(input)).max(0.0)
}

/// `InsightTokens`.
#[derive(Debug, Clone, Copy, Default)]
struct Tokens {
    input: f64,
    cached_input: f64,
    output: f64,
    reasoning: f64,
}

impl Tokens {
    /// `addTokens(into, row)`.
    fn add(&mut self, row: &Map<String, Value>) {
        let input = count(row.get("input"));
        self.input += fresh_input(row);
        self.cached_input += count(row.get("cachedInput")).min(input);
        self.output += count(row.get("output"));
        self.reasoning += count(row.get("reasoning"));
    }

    fn put(&self, out: &mut Map<String, Value>) {
        out.insert("input".into(), number_value(self.input));
        out.insert("cachedInput".into(), number_value(self.cached_input));
        out.insert("output".into(), number_value(self.output));
        out.insert("reasoning".into(), number_value(self.reasoning));
    }
}

/// `Date.parse` of an optional text field: `Ok(None)` for none or one that is not a time.
fn parsed_time(row: &Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    match row.get(key).and_then(Value::as_str) {
        None | Some("") => Ok(None),
        Some(text) => match js_date::parse(text) {
            Parsed::Ms(ms) => Ok(Some(ms)),
            Parsed::Invalid => Ok(None),
            Parsed::Unknown => Err(format!(
                "a usage row whose {key} ({text}) only V8's legacy date parser reads"
            )),
        },
    }
}

/// `rowDuration(row)`.
fn row_duration(row: &Map<String, Value>) -> Result<Option<f64>, String> {
    let has = |key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty())
    };
    if !has("startedAt") || !has("endedAt") {
        return Ok(None);
    }
    let (Some(ended), Some(started)) =
        (parsed_time(row, "endedAt")?, parsed_time(row, "startedAt")?)
    else {
        return Ok(None);
    };
    let span = ended - started;
    Ok((span.is_finite() && span >= 0.0).then_some(span))
}

fn failed(row: &Map<String, Value>) -> bool {
    row.get("outcome")
        .and_then(|outcome| outcome.get("status"))
        .and_then(Value::as_str)
        == Some("error")
}

fn money(n: Option<f64>) -> Value {
    n.map_or(Value::Null, number_value)
}

/// `totalsOf(rows, days)`.
fn totals_of(rows: &[(&Row, LocalTime)], days: usize) -> Result<Value, String> {
    let mut tokens = Tokens::default();
    let (mut turns, mut unpriced, mut errors, mut tools, mut duration_ms, mut timed) =
        (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    let mut cost: Option<f64> = None;
    let mut active: Vec<&str> = Vec::new();
    for (row, local) in rows {
        let row_value = &row.value;
        tokens.add(row_value);
        turns += 1.0;
        match price(row_value.get("costUsd")) {
            None => unpriced += 1.0,
            Some(price) => cost = Some(cost.unwrap_or(0.0) + price),
        }
        if failed(row_value) {
            errors += 1.0;
        }
        tools += count(row_value.get("tools"));
        if let Some(duration) = row_duration(row_value)? {
            duration_ms += duration;
            timed += 1.0;
        }
        if !active.contains(&local.day.as_str()) {
            active.push(&local.day);
        }
    }
    let mut out = Map::new();
    tokens.put(&mut out);
    out.insert("turns".into(), number_value(turns));
    out.insert("costUsd".into(), money(cost));
    out.insert("unpriced".into(), number_value(unpriced));
    out.insert("errors".into(), number_value(errors));
    out.insert("tools".into(), number_value(tools));
    out.insert("durationMs".into(), number_value(duration_ms));
    out.insert("timedTurns".into(), number_value(timed));
    out.insert("activeDays".into(), number_value(active.len() as f64));
    out.insert("days".into(), number_value(days as f64));
    Ok(Value::Object(out))
}

/// `InsightEntry` while rows are added.
struct Entry {
    key: String,
    label: String,
    tokens: Tokens,
    turns: f64,
    cost: Option<f64>,
    errors: f64,
    duration_ms: f64,
    timed: f64,
    driver_kind: Option<String>,
}

/// `entries(rows, keyOf)`.
fn entries(rows: &[&Row], by: GroupBy, with_driver: bool) -> Result<Value, String> {
    let mut found: Vec<Entry> = Vec::new();
    for row in rows {
        let value = &row.value;
        let (key, label) = usage_group_of(value, by);
        let index = match found.iter().position(|entry| entry.key == key) {
            Some(index) => index,
            None => {
                let driver_kind = with_driver
                    .then(|| value.get("driverKind").and_then(Value::as_str))
                    .flatten()
                    .filter(|kind| !kind.is_empty())
                    .map(str::to_owned);
                found.push(Entry {
                    key,
                    label,
                    tokens: Tokens::default(),
                    turns: 0.0,
                    cost: None,
                    errors: 0.0,
                    duration_ms: 0.0,
                    timed: 0.0,
                    driver_kind,
                });
                found.len() - 1
            }
        };
        let entry = &mut found[index];
        entry.tokens.add(value);
        entry.turns += 1.0;
        if let Some(price) = price(value.get("costUsd")) {
            entry.cost = Some(entry.cost.unwrap_or(0.0) + price);
        }
        if failed(value) {
            entry.errors += 1.0;
        }
        if let Some(duration) = row_duration(value)? {
            entry.duration_ms += duration;
            entry.timed += 1.0;
        }
    }
    let weight = |entry: &Entry| entry.tokens.input + entry.tokens.output;
    found.sort_by(|a, b| {
        let by_cost = b.cost.unwrap_or(-1.0) - a.cost.unwrap_or(-1.0);
        if by_cost != 0.0 && !by_cost.is_nan() {
            return order_of(by_cost);
        }
        order_of(weight(b) - weight(a))
    });
    Ok(Value::Array(
        found
            .iter()
            .map(|entry| {
                let mut out = Map::new();
                out.insert("key".into(), Value::from(entry.key.clone()));
                out.insert("label".into(), Value::from(entry.label.clone()));
                entry.tokens.put(&mut out);
                out.insert("turns".into(), number_value(entry.turns));
                out.insert("costUsd".into(), money(entry.cost));
                out.insert("errors".into(), number_value(entry.errors));
                out.insert("durationMs".into(), number_value(entry.duration_ms));
                out.insert("timedTurns".into(), number_value(entry.timed));
                if let Some(kind) = &entry.driver_kind {
                    out.insert("driverKind".into(), Value::from(kind.clone()));
                }
                Value::Object(out)
            })
            .collect(),
    ))
}

/// `InsightBucket` while rows are added.
struct Bucket {
    start: String,
    tokens: Tokens,
    turns: f64,
    cost: f64,
    unpriced: f64,
    errors: f64,
    duration_ms: f64,
    timed: f64,
    models: Vec<(String, f64)>,
    model_costs: Vec<(String, f64)>,
}

fn add_to(list: &mut Vec<(String, f64)>, key: &str, by: f64) {
    match list.iter_mut().find(|(known, _)| known == key) {
        Some((_, value)) => *value += by,
        None => list.push((key.to_owned(), by)),
    }
}

/// `summarizeInsights(rows, { from, to }, timeZone)`.
pub fn summarize_insights(
    rows: &[Row],
    from: &str,
    to: &str,
    zone: &Zone,
) -> Result<Value, String> {
    let day_list = days_between(from, to)?;
    let previous_from = shift_day(from, -(day_list.len() as i64))?;
    let previous_to = shift_day(from, -1)?;
    let mut current: Vec<(&Row, LocalTime)> = Vec::new();
    let mut before: Vec<(&Row, LocalTime)> = Vec::new();
    for row in rows {
        if !row.at.is_finite() {
            continue;
        }
        let when = parsed_time(&row.value, "startedAt")?.unwrap_or(row.at);
        let local = local_time(zone, when)?;
        if local.day.as_str() >= from && local.day.as_str() <= to {
            current.push((row, local));
        } else if local.day >= previous_from && local.day <= previous_to {
            before.push((row, local));
        }
    }
    let hourly = day_list.len() == 1;
    let starts: Vec<String> = if hourly {
        (0..24).map(|hour| format!("{from}T{hour:02}")).collect()
    } else {
        day_list.clone()
    };
    let mut buckets: Vec<Bucket> = starts
        .into_iter()
        .map(|start| Bucket {
            start,
            tokens: Tokens::default(),
            turns: 0.0,
            cost: 0.0,
            unpriced: 0.0,
            errors: 0.0,
            duration_ms: 0.0,
            timed: 0.0,
            models: Vec::new(),
            model_costs: Vec::new(),
        })
        .collect();
    let mut hours = [[0u32; 24]; 7];
    for (row, local) in &current {
        let value = &row.value;
        let key = if hourly {
            format!("{}T{:02}", local.day, local.hour)
        } else {
            local.day.clone()
        };
        let Some(bucket) = buckets.iter_mut().find(|bucket| bucket.start == key) else {
            return Err(format!("a local time ({key}) outside the period's buckets"));
        };
        bucket.tokens.add(value);
        bucket.turns += 1.0;
        let cost = price(value.get("costUsd"));
        match cost {
            None => bucket.unpriced += 1.0,
            Some(cost) => bucket.cost += cost,
        }
        if failed(value) {
            bucket.errors += 1.0;
        }
        if let Some(duration) = row_duration(value)? {
            bucket.duration_ms += duration;
            bucket.timed += 1.0;
        }
        let (model, _) = usage_group_of(value, GroupBy::Model);
        add_to(
            &mut bucket.models,
            &model,
            fresh_input(value) + count(value.get("output")),
        );
        add_to(&mut bucket.model_costs, &model, cost.unwrap_or(0.0));
        hours[local.weekday][local.hour] += 1;
    }
    let rows_now: Vec<&Row> = current.iter().map(|(row, _)| *row).collect();
    let pairs = |list: &[(String, f64)]| {
        Value::Object(
            list.iter()
                .map(|(key, value)| (key.clone(), number_value(*value)))
                .collect(),
        )
    };
    let buckets: Vec<Value> = buckets
        .iter()
        .map(|bucket| {
            let mut out = Map::new();
            out.insert("start".into(), Value::from(bucket.start.clone()));
            bucket.tokens.put(&mut out);
            out.insert("turns".into(), number_value(bucket.turns));
            out.insert("costUsd".into(), number_value(bucket.cost));
            out.insert("unpriced".into(), number_value(bucket.unpriced));
            out.insert("errors".into(), number_value(bucket.errors));
            out.insert("durationMs".into(), number_value(bucket.duration_ms));
            out.insert("timedTurns".into(), number_value(bucket.timed));
            out.insert("models".into(), pairs(&bucket.models));
            out.insert("modelCosts".into(), pairs(&bucket.model_costs));
            Value::Object(out)
        })
        .collect();
    Ok(json!({
        "from": from,
        "to": to,
        "timeZone": zone.name,
        "totals": totals_of(&current, day_list.len())?,
        "previous": totals_of(&before, day_list.len())?,
        "unit": if hourly { "hour" } else { "day" },
        "buckets": buckets,
        "hours": hours.iter().map(|day| day.to_vec()).collect::<Vec<_>>(),
        "models": entries(&rows_now, GroupBy::Model, true)?,
        "bots": entries(&rows_now, GroupBy::Bot, false)?,
        "engines": entries(&rows_now, GroupBy::Engine, false)?,
        "people": entries(&rows_now, GroupBy::User, false)?,
        "routines": entries(&rows_now, GroupBy::Routine, false)?,
        "departments": entries(&rows_now, GroupBy::Department, false)?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_resolve_as_intl_resolves_them() {
        // Recorded from Node 24.22.3 (ICU 78.3).
        for (zone, resolved) in [
            ("utc", Some("UTC")),
            ("Etc/UTC", Some("UTC")),
            ("GMT0", Some("UTC")),
            ("asia/kolkata", Some("Asia/Calcutta")),
            ("us/pacific", Some("America/Los_Angeles")),
            ("EST", Some("America/Panama")),
            ("America/new_york", Some("America/New_York")),
            ("aMeRiCa/PoRt-Au-PrInCe", Some("America/Port-au-Prince")),
            ("US/Pacific-New", Some("America/Los_Angeles")),
            ("+0530", Some("+05:30")),
            ("+05", Some("+05:00")),
            ("-00:00", Some("+00:00")),
            ("-00:30", Some("-00:30")),
            ("\u{2212}05:00", Some("-05:00")),
            ("+24:00", None),
            ("+05:30:00", None),
            ("Z", None),
            ("Factory", None),
            ("etc/unknown", None),
            ("GMT+5", None),
            ("Asia/\u{212a}olkata", None),
            ("", None),
        ] {
            assert_eq!(
                valid_time_zone(zone).unwrap().map(|zone| zone.name),
                resolved.map(str::to_owned),
                "{zone}"
            );
        }
        assert!(valid_time_zone("SystemV/AST4").is_err());
    }

    #[test]
    fn local_times_are_read_in_the_zone() {
        let zone = valid_time_zone("+05:30").unwrap().unwrap();
        // 2026-11-03T20:00Z is Wednesday 01h the next day at +05:30.
        assert_eq!(
            local_time(&zone, 1_793_736_000_000.0).unwrap(),
            LocalTime {
                day: "2026-11-04".to_owned(),
                weekday: 3,
                hour: 1
            }
        );
        let range = insight_read_range("2026-11-01", "2026-11-03").unwrap();
        assert_eq!(iso(range.from), "2026-10-28T00:00:00.000Z");
        assert_eq!(iso(range.to), "2026-11-04T23:59:59.999Z");
    }
}
