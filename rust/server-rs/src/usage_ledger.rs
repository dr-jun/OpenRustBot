//! Usage ledger (`<data>/usage/<YYYY-MM>.jsonl`, `0700`/`0600`) and spend-cap checks for
//! background side jobs (`server/usage-ledger.ts`, `server/usage-caps.ts`, `server/spend.ts`,
//! `server/side-jobs.ts:138-159`).
//!
//! The read side, for the usage routes (F32):
//! `server/usage-ledger.ts` as the usage routes read it (F32): the month files of
//! `<data>/usage/<YYYY-MM>.jsonl`, a period asked for in days, the rows grouped by bot, model,
//! person, day, engine, routine or department, and the rows as CSV.
//!
//! The ledger is the original's: one `JSON.stringify` of a `UsageRow` per line, appended when a
//! turn ends. This module only reads it. A line that does not parse, or is not a row
//! (`isUsageRow`), is skipped as the original skips it.
//!
//! A row is a JSON object whose other fields JavaScript reads with its own rules (`||`, `??`,
//! `String(...)`, `.toLowerCase()`). Every row the original writes has them in their types; a row
//! that has one in another type ([`plain`]) is refused as not ported, never read some other way.
//!
//! Not ported:
//! - a row whose `at` only V8's legacy date parser reads (see [`crate::js_date`]);
//! - a line `JSON.parse` reads and `serde_json` refuses (a lone surrogate, a number too large for
//!   a double);
//! - the turns this port runs book no row ([`UNBOOKED`]): once one has run, what the ledger says
//!   is not what the original's would say, and every answer read from it is refused.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::js::{Obj, iso, slice_utf16};
use crate::js_date::{self, Parsed};
use crate::js_text::{number_string, number_value};

const USAGE_DIR: &str = "usage";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapStops {
    Unattended,
    Everything,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageCapLimits {
    pub daily_usd: Option<f64>,
    pub monthly_usd: Option<f64>,
    pub daily_tokens: Option<u64>,
    pub monthly_tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PeriodTotals {
    pub usd: f64,
    pub tokens: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ServerTotals {
    pub day: PeriodTotals,
    pub month: PeriodTotals,
}

#[derive(Debug, Clone)]
pub struct UsageRowInput {
    pub bot_id: String,
    pub bot_name: String,
    pub section: Option<String>,
    pub thread_id: String,
    pub instance_id: String,
    pub driver_kind: String,
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cached_input: Option<u64>,
    pub cost_usd: Option<f64>,
    pub trigger_bot_id: String,
    pub at_ms: i64,
}

fn utc_zoned(at_ms: i64) -> jiff::Zoned {
    jiff::Timestamp::from_millisecond(at_ms)
        .unwrap_or_else(|_| jiff::Timestamp::now())
        .to_zoned(jiff::tz::TimeZone::UTC)
}

/// `dayKey(at)` (`server/usage-caps.ts:62`): `YYYY-MM-DD` in UTC.
pub fn day_key(at_ms: i64) -> String {
    let z = utc_zoned(at_ms);
    format!("{:04}-{:02}-{:02}", z.year(), z.month(), z.day())
}

/// `new Date(at_ms).toISOString()`: `YYYY-MM-DDTHH:MM:SS.mmmZ` in UTC.
pub fn iso_utc_ms(at_ms: i64) -> String {
    let z = utc_zoned(at_ms);
    let ms = z.subsec_nanosecond().clamp(0, 999_999_999) / 1_000_000;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        z.year(),
        z.month(),
        z.day(),
        z.hour(),
        z.minute(),
        z.second(),
        ms,
    )
}

/// `usageFileFor(dataDir, at)` (`server/usage-ledger.ts:107-109`).
pub fn usage_file_for(data_dir: &Path, at_ms: i64) -> PathBuf {
    data_dir
        .join(USAGE_DIR)
        .join(format!("{}.jsonl", month_key(at_ms)))
}

fn finite_non_neg(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite() && *v >= 0.0)
}

/// Formats and appends one usage row to `<data>/usage/<YYYY-MM>.jsonl` (`0700`/`0600`), matching
/// `appendUsage` (`server/usage-ledger.ts:115-151`) and `bookTurnUsage` (`server/index.ts:1342-1352`).
pub fn append_usage_row(data_dir: &Path, row: &UsageRowInput) -> Result<PathBuf, String> {
    let dir = data_dir.join(USAGE_DIR);
    let mut dir_builder = fs::DirBuilder::new();
    dir_builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir_builder.mode(0o700);
    }
    dir_builder
        .create(&dir)
        .map_err(|err| format!("{}: {err}", dir.display()))?;

    let at = iso_utc_ms(row.at_ms);
    let cost_usd = finite_non_neg(row.cost_usd);

    let mut obj = Map::new();
    obj.insert("botId".into(), Value::String(row.bot_id.clone()));
    obj.insert("botName".into(), Value::String(row.bot_name.clone()));
    obj.insert("threadId".into(), Value::String(row.thread_id.clone()));
    obj.insert("instanceId".into(), Value::String(row.instance_id.clone()));
    obj.insert("driverKind".into(), Value::String(row.driver_kind.clone()));
    obj.insert("model".into(), Value::String(row.model.clone()));
    obj.insert("input".into(), json!(row.input));
    obj.insert("output".into(), json!(row.output));
    if let Some(cached) = row.cached_input {
        obj.insert("cachedInput".into(), json!(cached));
    }
    match cost_usd {
        Some(cost) => {
            obj.insert("costUsd".into(), json!(cost));
            obj.insert("costSource".into(), Value::String("reported".to_owned()));
        }
        None => {
            obj.insert("costUsd".into(), Value::Null);
        }
    }
    obj.insert(
        "trigger".into(),
        json!({ "kind": "bot", "botId": row.trigger_bot_id }),
    );
    if let Some(section) = row.section.as_deref().filter(|s| !s.is_empty()) {
        obj.insert("section".into(), Value::String(section.to_owned()));
    }
    obj.insert("at".into(), Value::String(at));

    let line = format!("{}\n", Value::Object(obj));
    let file_path = usage_file_for(data_dir, row.at_ms);
    let mut open_opts = OpenOptions::new();
    open_opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }
    let mut file = open_opts
        .open(&file_path)
        .map_err(|err| format!("{}: {err}", file_path.display()))?;
    file.write_all(line.as_bytes())
        .map_err(|err| format!("{}: {err}", file_path.display()))?;
    Ok(file_path)
}

/// `capTokens(row)` (`server/usage-caps.ts:54-57`): fresh input plus output.
fn cap_tokens(input: u64, output: u64, cached_input: u64) -> u64 {
    input
        .saturating_sub(cached_input.min(input))
        .saturating_add(output)
}

fn json_non_neg_u64(value: Option<&Value>) -> Option<u64> {
    let n = value?.as_f64()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    Some(n.trunc() as u64)
}

fn is_valid_usage_row(obj: &Map<String, Value>) -> bool {
    obj.get("at").and_then(Value::as_str).is_some()
        && obj.get("botId").and_then(Value::as_str).is_some()
        && obj.get("model").and_then(Value::as_str).is_some()
        && obj
            .get("input")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
        && obj
            .get("output")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
        && obj
            .get("trigger")
            .and_then(Value::as_object)
            .and_then(|t| t.get("kind"))
            .and_then(Value::as_str)
            .is_some()
}

/// Reads `<data>/usage/<YYYY-MM>.jsonl` and computes server-wide UTC month and UTC day totals
/// (`usageTotals`, `server/usage-caps.ts:85-154`).
pub fn server_usage_totals(data_dir: &Path, now_ms: i64) -> ServerTotals {
    let month = month_key(now_ms);
    let day = day_key(now_ms);
    let file = usage_file_for(data_dir, now_ms);
    let Ok(text) = fs::read_to_string(&file) else {
        return ServerTotals::default();
    };
    let mut totals = ServerTotals::default();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !is_valid_usage_row(&obj) {
            continue;
        }
        let at = obj.get("at").and_then(Value::as_str).unwrap_or("");
        if !at.starts_with(&month) {
            continue;
        }
        let usd = obj
            .get("costUsd")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0);
        let input = json_non_neg_u64(obj.get("input")).unwrap_or(0);
        let output = json_non_neg_u64(obj.get("output")).unwrap_or(0);
        let cached = json_non_neg_u64(obj.get("cachedInput")).unwrap_or(0);
        let tokens = cap_tokens(input, output, cached);

        totals.month.usd += usd;
        totals.month.tokens = totals.month.tokens.saturating_add(tokens);
        if at.starts_with(&day) {
            totals.day.usd += usd;
            totals.day.tokens = totals.day.tokens.saturating_add(tokens);
        }
    }
    totals
}

fn parse_env_number(raw: Option<&String>, whole: bool) -> Option<f64> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val = trimmed.parse::<f64>().ok()?;
    if !val.is_finite() || val < 0.0 || (whole && val.fract() != 0.0) {
        return None;
    }
    Some(val)
}

fn positive_f64(value: Option<&Value>) -> Option<f64> {
    let n = value?.as_f64()?;
    (n.is_finite() && n > 0.0).then_some(n)
}

fn positive_u64(value: Option<&Value>) -> Option<u64> {
    let n = value?.as_f64()?;
    (n.is_finite() && n > 0.0 && n.fract() == 0.0 && n <= u64::MAX as f64).then_some(n as u64)
}

/// `effectiveCaps(cfg.usageCaps, env)` (`server/usage-caps.ts:213-227`) for server-level caps.
pub fn effective_server_caps(
    config: &Value,
    env: &HashMap<String, String>,
) -> (CapStops, UsageCapLimits) {
    let saved = config.get("usageCaps").and_then(Value::as_object);
    let saved_server = saved
        .and_then(|u| u.get("server"))
        .and_then(Value::as_object);
    let saved_stops = match saved.and_then(|u| u.get("stops")).and_then(Value::as_str) {
        Some("everything") => CapStops::Everything,
        _ => CapStops::Unattended,
    };
    let env_stops = env
        .get("OMB_USAGE_CAP_STOPS")
        .map(|s| s.trim().to_ascii_lowercase());
    let stops = match env_stops.as_deref() {
        Some("everything") => CapStops::Everything,
        Some("unattended") => CapStops::Unattended,
        _ => saved_stops,
    };

    let daily_usd = parse_env_number(env.get("OMB_USAGE_CAP_DAILY_USD"), false)
        .or_else(|| saved_server.and_then(|s| positive_f64(s.get("dailyUsd"))))
        .filter(|&v| v > 0.0);
    let monthly_usd = parse_env_number(env.get("OMB_USAGE_CAP_MONTHLY_USD"), false)
        .or_else(|| saved_server.and_then(|s| positive_f64(s.get("monthlyUsd"))))
        .filter(|&v| v > 0.0);
    let daily_tokens = parse_env_number(env.get("OMB_USAGE_CAP_DAILY_TOKENS"), true)
        .map(|v| v as u64)
        .or_else(|| saved_server.and_then(|s| positive_u64(s.get("dailyTokens"))))
        .filter(|&v| v > 0);
    let monthly_tokens = parse_env_number(env.get("OMB_USAGE_CAP_MONTHLY_TOKENS"), true)
        .map(|v| v as u64)
        .or_else(|| saved_server.and_then(|s| positive_u64(s.get("monthlyTokens"))))
        .filter(|&v| v > 0);

    (
        stops,
        UsageCapLimits {
            daily_usd,
            monthly_usd,
            daily_tokens,
            monthly_tokens,
        },
    )
}

/// Checks both the licensed monthly spend limit (`assertWithinBudget`, `server/spend.ts:47-60`)
/// and the open server usage caps (`usageCapGate.assertTurn(undefined, true)`,
/// `server/index.ts:5060`, `server/usage-caps.ts:259-262`) before a memory upkeep model call.
pub fn check_side_job_budget(
    data_dir: &Path,
    config: &Value,
    env: &HashMap<String, String>,
    entitled_budgets: bool,
    now_ms: i64,
) -> Result<(), String> {
    let monthly_budget = entitled_budgets
        .then(|| positive_f64(config.pointer("/budgets/monthlyUsd")))
        .flatten();
    let (stops, caps) = effective_server_caps(config, env);
    let check_caps = stops == CapStops::Everything
        && (caps.daily_usd.is_some()
            || caps.monthly_usd.is_some()
            || caps.daily_tokens.is_some()
            || caps.monthly_tokens.is_some());

    if monthly_budget.is_none() && !check_caps {
        return Ok(());
    }
    let totals = server_usage_totals(data_dir, now_ms);

    if let Some(limit) = monthly_budget
        && totals.month.usd >= limit
    {
        return Err(format!("Monthly spend limit of ${limit:.2} reached"));
    }
    if check_caps {
        if let Some(limit) = caps.daily_usd
            && totals.day.usd >= limit
        {
            return Err(format!("Server daily USD usage cap of ${limit:.2} reached"));
        }
        if let Some(limit) = caps.monthly_usd
            && totals.month.usd >= limit
        {
            return Err(format!(
                "Server monthly USD usage cap of ${limit:.2} reached"
            ));
        }
        if let Some(limit) = caps.daily_tokens
            && totals.day.tokens >= limit
        {
            return Err(format!(
                "Server daily token usage cap of {limit} tokens reached"
            ));
        }
        if let Some(limit) = caps.monthly_tokens
            && totals.month.tokens >= limit
        {
            return Err(format!(
                "Server monthly token usage cap of {limit} tokens reached"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("orb-usage-ledger-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn appends_jsonl_with_0700_0600_modes_and_enforces_usage_caps_and_budgets() {
        let dir = temp_dir("caps");
        let now_ms = 1_796_256_000_000_i64; // 2026-12-03T00:00:00.000Z
        let path = append_usage_row(
            &dir,
            &UsageRowInput {
                bot_id: "bot-1".into(),
                bot_name: "Ada".into(),
                section: Some("Ops".into()),
                thread_id: "memory-0001".into(),
                instance_id: "claude".into(),
                driver_kind: "claudeAgent".into(),
                model: "claude-haiku-5-5".into(),
                input: 120,
                output: 30,
                cached_input: Some(20),
                cost_usd: Some(0.05),
                trigger_bot_id: "bot-1".into(),
                at_ms: now_ms,
            },
        )
        .unwrap();

        assert_eq!(path, dir.join("usage").join("2026-12.jsonl"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(dir.join("usage"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }
        let line = fs::read_to_string(&path).unwrap();
        let row: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(row["botId"], "bot-1");
        assert_eq!(row["threadId"], "memory-0001");
        assert_eq!(row["trigger"], json!({ "kind": "bot", "botId": "bot-1" }));
        assert_eq!(row["costSource"], "reported");
        assert_eq!(row["section"], "Ops");

        let totals = server_usage_totals(&dir, now_ms);
        assert!((totals.day.usd - 0.05).abs() < 1e-9);
        assert_eq!(totals.day.tokens, 130); // (120 - 20) + 30

        let empty_env = HashMap::new();
        // `stops: "unattended"` does not block side jobs (`personWaiting = true`).
        let cfg_unattended = json!({
            "usageCaps": { "stops": "unattended", "server": { "dailyTokens": 100 } }
        });
        assert!(check_side_job_budget(&dir, &cfg_unattended, &empty_env, false, now_ms).is_ok());

        // `stops: "everything"` blocks once cap is reached.
        let cfg_everything = json!({
            "usageCaps": { "stops": "everything", "server": { "dailyTokens": 100 } }
        });
        assert!(check_side_job_budget(&dir, &cfg_everything, &empty_env, false, now_ms).is_err());

        // Env overrides config.json field by field.
        let env_override = HashMap::from([
            ("OMB_USAGE_CAP_STOPS".into(), "everything".into()),
            ("OMB_USAGE_CAP_DAILY_USD".into(), "0.05".into()),
        ]);
        assert!(check_side_job_budget(&dir, &json!({}), &env_override, false, now_ms).is_err());

        // Licensed monthly budget (`budgets.monthlyUsd`): ignored when unlicensed, enforced when entitled.
        let cfg_budget = json!({ "budgets": { "monthlyUsd": 0.04 } });
        assert!(check_side_job_budget(&dir, &cfg_budget, &empty_env, false, now_ms).is_ok());
        assert!(check_side_job_budget(&dir, &cfg_budget, &empty_env, true, now_ms).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}

// ---- read side (F32 routes) ----

/// `<data>/usage`.
pub const DIR: &str = "usage";

/// A file in [`DIR`] this port leaves when it runs a turn: the turn books no row, so the ledger
/// is short of it from then on. It is never removed.
pub const UNBOOKED: &str = ".rust-unbooked";

/// The words of a refusal for a ledger this port's turns have left short.
pub const UNBOOKED_REFUSAL: &str = "usage read from a ledger that is missing the turns OpenRustBot ran: booking a turn's usage is not ported";

const MAX_RANGE_DAYS: i64 = 366;
const DAY_MS: i64 = 86_400_000;

/// `{ from, to }` of `parseUsageRange`, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub from: i64,
    pub to: i64,
}

/// The UTC year, month (1 to 12) and day of a moment.
pub fn civil(ms: i64) -> (i64, i64, i64) {
    js_date::civil_from_days(ms.div_euclid(DAY_MS))
}

/// `monthKey(at)`: `YYYY-MM` in UTC (the year as `getUTCFullYear()` writes it).
pub fn month_key(ms: i64) -> String {
    let (year, month, _) = civil(ms);
    format!("{year}-{month:02}")
}

/// `parseUsageRange(from, to, now)`: two days `YYYY-MM-DD`, the second to its last millisecond;
/// the first of this UTC month and now when either is not given (or empty). None when a day is
/// not one (`2026-02-31`), the first is after the second, or they are more than 366 days apart.
pub fn parse_usage_range(from: Option<&str>, to: Option<&str>, now: i64) -> Option<Range> {
    fn day(text: &str, end_of_day: bool) -> Option<i64> {
        let bytes = text.as_bytes();
        if bytes.len() != 10
            || bytes[4] != b'-'
            || bytes[7] != b'-'
            || ![0..4, 5..7, 8..10]
                .iter()
                .all(|part| bytes[part.clone()].iter().all(u8::is_ascii_digit))
        {
            return None;
        }
        let number = |part: std::ops::Range<usize>| -> i64 { text[part].parse().unwrap_or(0) };
        let (year, month, date) = (number(0..4), number(5..7), number(8..10));
        let at = if end_of_day {
            js_date::utc(year, month - 1, date, 23, 59, 59, 999)
        } else {
            js_date::utc(year, month - 1, date, 0, 0, 0, 0)
        };
        let (_, got_month, got_day) = civil(at);
        (got_month == month && got_day == date).then_some(at)
    }
    let start = match from.filter(|text| !text.is_empty()) {
        Some(text) => day(text, false)?,
        None => {
            let (year, month, _) = civil(now);
            js_date::utc(year, month - 1, 1, 0, 0, 0, 0)
        }
    };
    let end = match to.filter(|text| !text.is_empty()) {
        Some(text) => day(text, true)?,
        None => now,
    };
    if start > end || end - start > MAX_RANGE_DAYS * DAY_MS {
        return None;
    }
    Some(Range {
        from: start,
        to: end,
    })
}

/// `monthsBetween(from, to)`: every month key from `from`'s month to the one holding `to`.
pub fn months_between(from: i64, to: i64) -> Vec<String> {
    let (year, month, _) = civil(from);
    // `Date.UTC` makes the first (a year below 100 is one of the 1900s); `setUTCMonth` the rest.
    let mut cursor = js_date::utc(year, month - 1, 1, 0, 0, 0, 0);
    let mut keys = Vec::new();
    while cursor <= to {
        keys.push(month_key(cursor));
        let (year, month, _) = civil(cursor);
        cursor = js_date::days_from_civil(year + month / 12, month % 12 + 1, 1) * DAY_MS;
    }
    keys
}

/// One row of the ledger, with `Date.parse(at)`.
#[derive(Debug, Clone)]
pub struct Row {
    pub value: Obj,
    /// `NaN` for an `at` that is not a time.
    pub at: f64,
}

impl Row {
    pub fn str(&self, key: &str) -> Option<&str> {
        self.value.get(key).and_then(Value::as_str)
    }

    pub fn trigger(&self) -> &Obj {
        static EMPTY: std::sync::OnceLock<Obj> = std::sync::OnceLock::new();
        self.value
            .get("trigger")
            .and_then(Value::as_object)
            .unwrap_or_else(|| EMPTY.get_or_init(Obj::new))
    }
}

/// `isUsageRow(value)`.
pub fn is_usage_row(value: &Value) -> bool {
    let Some(row) = value.as_object() else {
        return false;
    };
    row.get("at").is_some_and(Value::is_string)
        && row.get("botId").is_some_and(Value::is_string)
        && row.get("model").is_some_and(Value::is_string)
        && row.get("input").is_some_and(Value::is_number)
        && row.get("output").is_some_and(Value::is_number)
        && row
            .get("trigger")
            .and_then(Value::as_object)
            .is_some_and(|trigger| trigger.get("kind").is_some_and(Value::is_string))
}

/// Absent, `null` or a string.
fn text_or_none(map: &Obj, key: &str) -> bool {
    map.get(key)
        .is_none_or(|value| value.is_null() || value.is_string())
}

/// Absent, `null` or a number.
fn number_or_none(map: &Obj, key: &str) -> bool {
    map.get(key)
        .is_none_or(|value| value.is_null() || value.is_number())
}

/// Whether every field of a row that some reader of it takes is in the type the original writes
/// it in. Absent and `null` read alike in all of them (`??`, `||`, a truthiness test).
pub fn plain(row: &Obj) -> bool {
    let trigger_plain = row
        .get("trigger")
        .and_then(Value::as_object)
        .is_some_and(|trigger| {
            ["email", "label", "routineId"]
                .iter()
                .all(|key| text_or_none(trigger, key))
        });
    let parent_plain = match row.get("parent") {
        None | Some(Value::Null) => true,
        Some(Value::Object(parent)) => {
            parent.get("threadId").is_some_and(Value::is_string)
                && parent.get("turnId").is_some_and(Value::is_string)
        }
        Some(_) => false,
    };
    let outcome_plain = match row.get("outcome") {
        None | Some(Value::Null) => true,
        Some(Value::Object(outcome)) => {
            text_or_none(outcome, "status") && text_or_none(outcome, "reason")
        }
        Some(_) => false,
    };
    row.get("threadId").is_some_and(Value::is_string)
        && row.get("driverKind").is_some_and(Value::is_string)
        && [
            "botName",
            "instanceId",
            "costSource",
            "section",
            "turnId",
            "startedAt",
            "endedAt",
            "usageStatus",
        ]
        .iter()
        .all(|key| text_or_none(row, key))
        && ["cachedInput", "costUsd", "steps", "tools", "toolErrors"]
            .iter()
            .all(|key| number_or_none(row, key))
        && trigger_plain
        && parent_plain
        && outcome_plain
}

/// How a file is cut into lines: `text.split("\n")` (the ledger's own readers), or as
/// `readline` cuts it (`\n`, `\r\n` and a lone `\r`, the trace reader's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lines {
    Newline,
    Readline,
}

pub fn lines(text: &str, cut: Lines) -> Vec<&str> {
    match cut {
        Lines::Newline => text.split('\n').collect(),
        Lines::Readline => {
            let mut out = Vec::new();
            let mut start = 0;
            let bytes = text.as_bytes();
            let mut at = 0;
            while at < bytes.len() {
                match bytes[at] {
                    b'\n' => {
                        out.push(&text[start..at]);
                        start = at + 1;
                    }
                    b'\r' => {
                        out.push(&text[start..at]);
                        if bytes.get(at + 1) == Some(&b'\n') {
                            at += 1;
                        }
                        start = at + 1;
                    }
                    _ => {}
                }
                at += 1;
            }
            if start < bytes.len() {
                out.push(&text[start..]);
            }
            out
        }
    }
}

/// `JSON.parse(line)`: the value, none where it throws, or `Err` where `JSON.parse` reads what
/// `serde_json` does not.
pub fn parse_line(line: &str) -> Result<Option<Value>, String> {
    match serde_json::from_str::<Value>(line) {
        Ok(value) => Ok(Some(value)),
        Err(_) if crate::js_text::json_parse(line).is_some() => Err(
            "a usage ledger line JSON.parse reads and this port does not (a lone surrogate or a number too large)"
                .to_owned(),
        ),
        Err(_) => Ok(None),
    }
}

/// `parseMonth(text)`: the file's rows, in file order. `Err` names what is not ported.
pub fn parse_rows(text: &str, cut: Lines) -> Result<Vec<Row>, String> {
    let mut rows = Vec::new();
    for line in lines(text, cut) {
        if line.is_empty() {
            continue;
        }
        let Some(value) = parse_line(line)? else {
            continue;
        };
        if !is_usage_row(&value) {
            continue;
        }
        let Value::Object(value) = value else {
            continue;
        };
        let at = match js_date::parse_value(value.get("at")) {
            Parsed::Ms(ms) => ms,
            Parsed::Invalid => f64::NAN,
            Parsed::Unknown => {
                return Err(format!(
                    "a usage row whose time ({}) only V8's legacy date parser reads",
                    value.get("at").and_then(Value::as_str).unwrap_or("")
                ));
            }
        };
        rows.push(Row { value, at });
    }
    Ok(rows)
}

/// The text of a month file, or none when it is not there. Read as Node reads `"utf8"`.
pub fn read_text(file: &Path) -> Result<Option<String>, String> {
    match std::fs::read(file) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        // `monthRows(file, false)`: a file that cannot be read has no rows.
        Err(_) => Ok(None),
    }
}

/// Whether a turn this port ran has left the ledger short.
pub fn unbooked(data_dir: &Path) -> bool {
    data_dir.join(DIR).join(UNBOOKED).exists()
}

/// Marks the ledger short: a turn starts that books no row. `usage/` is made as the original
/// makes it (0700), the mark 0600.
pub fn mark_unbooked(data_dir: &Path) {
    let dir = data_dir.join(DIR);
    let file = dir.join(UNBOOKED);
    if file.exists() {
        return;
    }
    if std::fs::create_dir_all(&dir).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let _ = crate::store::write_atomic(&file, "");
    }
}

/// `readUsage(dataDir, range)`: the rows booked in the period, month by month in file order.
pub fn read_usage(data_dir: &Path, range: Range) -> Result<Vec<Row>, String> {
    if unbooked(data_dir) {
        return Err(UNBOOKED_REFUSAL.to_owned());
    }
    let mut rows = Vec::new();
    for key in months_between(range.from, range.to) {
        let Some(text) = read_text(&data_dir.join(DIR).join(format!("{key}.jsonl")))? else {
            continue;
        };
        for row in parse_rows(&text, Lines::Newline)? {
            if row.at >= range.from as f64 && row.at <= range.to as f64 {
                if !plain(&row.value) {
                    return Err(
                        "a usage row with a field in a type the original does not write".to_owned(),
                    );
                }
                rows.push(row);
            }
        }
    }
    Ok(rows)
}

/// `clean(value)`: a whole number of at least 0, 0 for anything else.
pub fn clean(value: Option<&Value>) -> f64 {
    match value.and_then(Value::as_f64) {
        Some(n) if n.is_finite() => n.trunc().max(0.0),
        _ => 0.0,
    }
}

/// `finiteOrNull(value)`.
pub fn finite_or_null(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)
}

/// `costSourceOf(row)`.
pub fn cost_source_of(row: &Obj) -> Option<&'static str> {
    finite_or_null(row.get("costUsd"))?;
    Some(
        if row.get("costSource").and_then(Value::as_str) == Some("estimated") {
            "estimated"
        } else {
            "reported"
        },
    )
}

/// `a ?? b` over a row's optional text fields (absent and `null` both give way).
fn either<'a>(map: &'a Obj, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| map.get(*key).and_then(Value::as_str))
}

/// `PRIVATE_ROUTINE.routineId`.
const PRIVATE_ROUTINE_ID: &str = "private";

/// `triggerKey(trigger)`.
pub fn trigger_key(trigger: &Obj) -> String {
    match trigger.get("kind").and_then(Value::as_str).unwrap_or("") {
        "user" => {
            let who = either(trigger, &["email", "label"])
                .unwrap_or("")
                .to_lowercase();
            format!("user:{}", if who.is_empty() { "unknown" } else { &who })
        }
        "owner" => "owner".to_owned(),
        "routine" => format!(
            "routine:{}",
            either(trigger, &["routineId", "label"]).unwrap_or("unknown")
        ),
        "helper" => "helper".to_owned(),
        _ => "bot".to_owned(),
    }
}

/// `triggerLabel(trigger)`.
pub fn trigger_label(trigger: &Obj) -> String {
    match trigger.get("kind").and_then(Value::as_str).unwrap_or("") {
        "user" => either(trigger, &["email", "label"])
            .unwrap_or("Signed-in user")
            .to_owned(),
        "owner" => "This computer".to_owned(),
        "routine" => {
            if trigger.get("routineId").and_then(Value::as_str) == Some(PRIVATE_ROUTINE_ID) {
                "Private routine".to_owned()
            } else {
                format!(
                    "Routine: {}",
                    either(trigger, &["label", "routineId"]).unwrap_or("unknown")
                )
            }
        }
        "helper" => "Helper model".to_owned(),
        _ => "Bot to bot".to_owned(),
    }
}

/// `UsageGroupBy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    Bot,
    Model,
    User,
    Day,
    Engine,
    Routine,
    Department,
}

/// `USAGE_GROUPINGS`, in its order.
pub const GROUPINGS: [(&str, GroupBy); 7] = [
    ("bot", GroupBy::Bot),
    ("model", GroupBy::Model),
    ("user", GroupBy::User),
    ("day", GroupBy::Day),
    ("engine", GroupBy::Engine),
    ("routine", GroupBy::Routine),
    ("department", GroupBy::Department),
];

impl GroupBy {
    pub fn from_name(name: &str) -> Option<Self> {
        GROUPINGS
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, by)| *by)
    }

    pub fn as_str(self) -> &'static str {
        GROUPINGS
            .iter()
            .find(|(_, by)| *by == self)
            .map_or("bot", |(name, _)| name)
    }
}

/// `row.botName || row.botId`.
pub fn bot_label(row: &Obj) -> &str {
    match row.get("botName").and_then(Value::as_str) {
        Some(name) if !name.is_empty() => name,
        _ => row.get("botId").and_then(Value::as_str).unwrap_or(""),
    }
}

/// `usageGroupOf(row, groupBy)`: the group's key and label.
pub fn usage_group_of(row: &Obj, by: GroupBy) -> (String, String) {
    let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("");
    static EMPTY: std::sync::OnceLock<Obj> = std::sync::OnceLock::new();
    let trigger = row
        .get("trigger")
        .and_then(Value::as_object)
        .unwrap_or_else(|| EMPTY.get_or_init(Obj::new));
    match by {
        GroupBy::Bot => (format!("bot:{}", text("botId")), bot_label(row).to_owned()),
        GroupBy::Model => (
            format!("model:{}/{}", text("driverKind"), text("model")),
            text("model").to_owned(),
        ),
        GroupBy::User => match trigger.get("email").and_then(Value::as_str) {
            Some(email) if !email.is_empty() => {
                (format!("user:{}", email.to_lowercase()), email.to_owned())
            }
            _ => (trigger_key(trigger), trigger_label(trigger)),
        },
        GroupBy::Day => {
            let day = slice_utf16(text("at"), 0, 10);
            (format!("day:{day}"), day)
        }
        GroupBy::Routine => {
            if trigger.get("kind").and_then(Value::as_str) == Some("routine") {
                (
                    trigger_key(trigger),
                    either(trigger, &["label", "routineId"])
                        .unwrap_or("unknown")
                        .to_owned(),
                )
            } else {
                ("manual".to_owned(), "Not from a routine".to_owned())
            }
        }
        GroupBy::Department => {
            let section = text("section");
            (format!("department:{section}"), section.to_owned())
        }
        GroupBy::Engine => (
            format!("engine:{}", text("driverKind")),
            text("driverKind").to_owned(),
        ),
    }
}

/// `UsageGroup` while rows are booked into it.
#[derive(Debug, Clone)]
struct Group {
    key: String,
    label: String,
    turns: f64,
    input: f64,
    output: f64,
    cached_input: f64,
    cost_usd: Option<f64>,
    estimated_usd: Option<f64>,
    unpriced: f64,
    bar_tokens: f64,
    segments: Option<Vec<Group>>,
}

impl Group {
    /// `emptyGroup(key, label)`.
    fn new(key: String, label: String) -> Self {
        Self {
            key,
            label,
            turns: 0.0,
            input: 0.0,
            output: 0.0,
            cached_input: 0.0,
            cost_usd: None,
            estimated_usd: None,
            unpriced: 0.0,
            bar_tokens: 0.0,
            segments: None,
        }
    }

    /// `add(group, row, prices)` with no prices: `billableUsd` stays null.
    fn add(&mut self, row: &Obj) {
        let input = clean(row.get("input"));
        let output = clean(row.get("output"));
        let cached_input = clean(row.get("cachedInput"));
        self.turns += 1.0;
        self.input += input;
        self.output += output;
        self.cached_input += cached_input;
        self.bar_tokens += (input - cached_input.min(input)).max(0.0) + output;
        match finite_or_null(row.get("costUsd")) {
            None => self.unpriced += 1.0,
            Some(cost) => {
                self.cost_usd = Some(self.cost_usd.unwrap_or(0.0) + cost);
                if cost_source_of(row) == Some("estimated") {
                    self.estimated_usd = Some(self.estimated_usd.unwrap_or(0.0) + cost);
                }
            }
        }
    }

    fn to_value(&self) -> Value {
        let money = |n: Option<f64>| n.map_or(Value::Null, number_value);
        let mut out = Map::new();
        out.insert("key".into(), Value::from(self.key.clone()));
        out.insert("label".into(), Value::from(self.label.clone()));
        out.insert("turns".into(), number_value(self.turns));
        out.insert("input".into(), number_value(self.input));
        out.insert("output".into(), number_value(self.output));
        out.insert("cachedInput".into(), number_value(self.cached_input));
        out.insert("costUsd".into(), money(self.cost_usd));
        out.insert("estimatedUsd".into(), money(self.estimated_usd));
        out.insert("unpriced".into(), number_value(self.unpriced));
        out.insert("billableUsd".into(), Value::Null);
        out.insert("barTokens".into(), number_value(self.bar_tokens));
        if let Some(segments) = &self.segments {
            out.insert(
                "segments".into(),
                Value::Array(segments.iter().map(Group::to_value).collect()),
            );
        }
        Value::Object(out)
    }
}

/// A JavaScript comparator's answer as an order: below 0 first, above 0 second, else as it was
/// (`NaN` included).
pub fn order_of(difference: f64) -> std::cmp::Ordering {
    if difference < 0.0 {
        std::cmp::Ordering::Less
    } else if difference > 0.0 {
        std::cmp::Ordering::Greater
    } else {
        std::cmp::Ordering::Equal
    }
}

/// `summarizeUsage(rows, groupBy, null, splitBy)`: `{ groups, total }` as two values.
pub fn summarize_usage(
    rows: &[Row],
    group_by: GroupBy,
    split_by: Option<GroupBy>,
) -> (Value, Value) {
    let mut groups: Vec<Group> = Vec::new();
    let mut total = Group::new("total".to_owned(), "total".to_owned());
    let split = split_by.filter(|split| *split != group_by);
    for row in rows {
        let (key, label) = usage_group_of(&row.value, group_by);
        let index = match groups.iter().position(|group| group.key == key) {
            Some(index) => index,
            None => {
                groups.push(Group::new(key, label));
                groups.len() - 1
            }
        };
        let group = &mut groups[index];
        group.add(&row.value);
        total.add(&row.value);
        let Some(split) = split else {
            continue;
        };
        let (piece_key, piece_label) = usage_group_of(&row.value, split);
        let inside = group.segments.get_or_insert_with(Vec::new);
        let piece = match inside.iter().position(|piece| piece.key == piece_key) {
            Some(index) => &mut inside[index],
            None => {
                inside.push(Group::new(piece_key, piece_label));
                inside.last_mut().expect("just pushed")
            }
        };
        piece.add(&row.value);
    }
    for group in &mut groups {
        if let Some(segments) = &mut group.segments {
            segments.sort_by(|a, b| order_of(b.bar_tokens - a.bar_tokens));
        }
    }
    if group_by == GroupBy::Day {
        // `localeCompare` of `day:` and the first ten units of a time `Date.parse` read: the
        // year, month and day digits with their hyphens, where it orders as the units do.
        groups.sort_by(|a, b| a.key.cmp(&b.key));
    } else {
        groups.sort_by(|a, b| {
            let cost_a = a.cost_usd.unwrap_or(f64::NEG_INFINITY);
            let cost_b = b.cost_usd.unwrap_or(f64::NEG_INFINITY);
            let by_cost = cost_b - cost_a;
            if by_cost != 0.0 && !by_cost.is_nan() {
                return order_of(by_cost);
            }
            order_of(b.input + b.output - (a.input + a.output))
        });
    }
    (
        Value::Array(groups.iter().map(Group::to_value).collect()),
        total.to_value(),
    )
}

/// `csvCell(value)`.
pub fn csv_cell(value: Option<&str>) -> String {
    let Some(text) = value else {
        return String::new();
    };
    let safe = if text.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{text}")
    } else {
        text.to_owned()
    };
    if safe.contains(['"', ',', '\n', '\r']) {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}

/// `usageCsv(rows, null)`.
pub fn usage_csv(rows: &[Row]) -> String {
    let mut lines = vec![
        "time,bot,model,engine,triggered_by,input_tokens,output_tokens,cached_input_tokens,cost_usd,cost_source,thread,department,person"
            .to_owned(),
    ];
    for row in rows {
        let value = &row.value;
        let text = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or("");
        let trigger = row.trigger();
        let cells = [
            Some(text("at").to_owned()),
            Some(bot_label(value).to_owned()),
            Some(text("model").to_owned()),
            Some(text("driverKind").to_owned()),
            Some(trigger_label(trigger)),
            Some(number_string(clean(value.get("input")))),
            Some(number_string(clean(value.get("output")))),
            Some(number_string(clean(value.get("cachedInput")))),
            finite_or_null(value.get("costUsd")).map(number_string),
            cost_source_of(value).map(str::to_owned),
            Some(text("threadId").to_owned()),
            Some(text("section").to_owned()),
            Some(
                trigger
                    .get("email")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ),
        ];
        lines.push(
            cells
                .iter()
                .map(|cell| csv_cell(cell.as_deref()))
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    lines.join("\n") + "\n"
}

/// `notBilledShare(rows, onPlan)`: `onPlan` answers for an instance id (none for a row with no
/// `instanceId`), or `Err` with what is not ported.
pub fn not_billed_share(
    rows: &[Row],
    on_plan: impl Fn(Option<&str>) -> Result<bool, String>,
) -> Result<Value, String> {
    let mut usd = 0.0;
    let mut turns = 0.0;
    let mut plans: Vec<(Option<String>, bool)> = Vec::new();
    for row in rows {
        let Some(cost) = row.value.get("costUsd").and_then(Value::as_f64) else {
            continue;
        };
        if cost.is_nan() || cost <= 0.0 {
            continue;
        }
        let instance = row.str("instanceId").map(str::to_owned);
        let plan = match plans.iter().find(|(id, _)| *id == instance) {
            Some((_, plan)) => *plan,
            None => {
                let plan = on_plan(instance.as_deref())?;
                plans.push((instance, plan));
                plan
            }
        };
        if !plan {
            continue;
        }
        usd += cost;
        turns += 1.0;
    }
    Ok(json!({ "usd": number_value(usd), "turns": number_value(turns) }))
}

/// `date.toISOString().slice(0, 10)`.
pub fn day_stamp(ms: i64) -> String {
    iso(ms)[..10].to_owned()
}

#[cfg(test)]
mod read_tests {
    use super::*;

    #[test]
    fn a_period_is_read_as_parse_usage_range_reads_it() {
        // 2026-11-29T12:00:00Z.
        let now = 1_795_953_600_000;
        let range = parse_usage_range(None, None, now).unwrap();
        assert_eq!(iso(range.from), "2026-11-01T00:00:00.000Z");
        assert_eq!(range.to, now);
        let range = parse_usage_range(Some("2026-02-01"), Some("2026-02-28"), now).unwrap();
        assert_eq!(iso(range.to), "2026-02-28T23:59:59.999Z");
        assert_eq!(parse_usage_range(Some("2026-02-31"), None, now), None);
        assert_eq!(
            parse_usage_range(Some("2026-03-01"), Some("2026-02-01"), now),
            None
        );
        assert_eq!(
            parse_usage_range(Some("2025-01-01"), Some("2026-01-02"), now),
            None
        );
        assert!(parse_usage_range(Some("2025-01-01"), Some("2026-01-01"), now).is_some());
        // A year below 100 is one of the 1900s, as `Date.UTC` makes it.
        let range = parse_usage_range(Some("0026-01-01"), Some("0026-01-02"), now).unwrap();
        assert_eq!(iso(range.from), "1926-01-01T00:00:00.000Z");
        assert_eq!(
            months_between(range.from, range.to),
            vec!["1926-01".to_owned()]
        );
        assert_eq!(parse_usage_range(Some(""), Some(""), now).unwrap().to, now);
        assert_eq!(parse_usage_range(Some("2026-1-01"), None, now), None);
    }

    #[test]
    fn cells_are_neutralised_and_quoted() {
        assert_eq!(csv_cell(None), "");
        assert_eq!(csv_cell(Some("=SUM(A1)")), "'=SUM(A1)");
        assert_eq!(csv_cell(Some("a,b")), "\"a,b\"");
        assert_eq!(csv_cell(Some("-\"x\"")), "\"'-\"\"x\"\"\"");
        assert_eq!(csv_cell(Some("plain")), "plain");
    }

    #[test]
    fn readline_cuts_at_every_line_end() {
        assert_eq!(
            lines("a\r\nb\rc\nd", Lines::Readline),
            vec!["a", "b", "c", "d"]
        );
        assert_eq!(lines("a\n", Lines::Readline), vec!["a"]);
        assert_eq!(lines("a\n", Lines::Newline), vec!["a", ""]);
    }
}
