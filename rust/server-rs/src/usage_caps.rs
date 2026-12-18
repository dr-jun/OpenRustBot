//! K153: the usage caps (`server/usage-caps.ts`, the view and gate of
//! `server/host/usage-cap-gate.ts`, the save of `server/routes/usage-caps.ts`), feature F32.
//!
//! What has been used this UTC day and month, by the server and by each bot, in the ledger's
//! dollars and in tokens; which caps that use has reached; the caps as `GET /api/usage/caps`
//! shows them, and `config.json`'s `usageCaps` as `PUT` saves them. The saved caps' shape is
//! [`crate::usage_caps_config`]'s; what the environment sets (`OMB_USAGE_CAP_*`) wins field by field.
//!
//! Not ported:
//! - the 80% line and the reached notice a booked turn leaves (`booked`, `cap-notices.json`): no
//!   turn here books usage (see [`crate::usage_ledger::UNBOOKED`]);
//! - a turn a reached cap stops: its refusal (409 `spend_cap`) and notice are not ported, so such
//!   a turn is refused as not ported ([`turn_refusal`]); so is any turn that a cap could stop
//!   once the ledger is short of a turn run here;
//! - a `config.json` whose `usageCaps` the schema refuses: the original then ignores the whole
//!   file, and every answer that reads the caps is refused as not ported;
//! - the original keeps a month's totals for 15 seconds and then reads only what was appended:
//!   this port reads the month file whole each time, which is the same while the file only grows.

use std::collections::HashMap;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::js::{iso, trim};
use crate::js_date;
use crate::js_text::{number_value, round};
use crate::memory_upkeep::json::Js;
use crate::usage_caps_config::{CapLimits, CapStops, UsageCapsConfig, parse_usage_caps};
use crate::usage_ledger::{self, DIR, UNBOOKED_REFUSAL, month_key};

/// `CAP_WARN_PERCENT`.
pub const CAP_WARN_PERCENT: f64 = 80.0;
const DAY_MS: i64 = 86_400_000;

/// `CapPeriod`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
    Day,
    Month,
}

/// `CapUnit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Usd,
    Tokens,
}

/// One row of `CAP_FIELDS`.
pub struct CapField {
    pub field: &'static str,
    pub period: Period,
    pub unit: Unit,
    pub env: &'static str,
}

/// `CAP_FIELDS`, in its order (the order of [`Limits`]).
pub const CAP_FIELDS: [CapField; 4] = [
    CapField {
        field: "dailyUsd",
        period: Period::Day,
        unit: Unit::Usd,
        env: "OMB_USAGE_CAP_DAILY_USD",
    },
    CapField {
        field: "monthlyUsd",
        period: Period::Month,
        unit: Unit::Usd,
        env: "OMB_USAGE_CAP_MONTHLY_USD",
    },
    CapField {
        field: "dailyTokens",
        period: Period::Day,
        unit: Unit::Tokens,
        env: "OMB_USAGE_CAP_DAILY_TOKENS",
    },
    CapField {
        field: "monthlyTokens",
        period: Period::Month,
        unit: Unit::Tokens,
        env: "OMB_USAGE_CAP_MONTHLY_TOKENS",
    },
];

/// `CAP_STOPS_ENV`.
pub const CAP_STOPS_ENV: &str = "OMB_USAGE_CAP_STOPS";

/// A `CapLimits` as numbers, in [`CAP_FIELDS`]' order.
pub type Limits = [Option<f64>; 4];

pub fn limits_of(caps: &CapLimits) -> Limits {
    [
        caps.daily_usd,
        caps.monthly_usd,
        caps.daily_tokens.map(|n| n as f64),
        caps.monthly_tokens.map(|n| n as f64),
    ]
}

/// A `CapLimits` object with the fields that are set, in [`CAP_FIELDS`]' order.
pub fn limits_value(limits: &Limits) -> Value {
    let mut out = Map::new();
    for (field, value) in CAP_FIELDS.iter().zip(limits) {
        if let Some(value) = value {
            out.insert(field.field.into(), number_value(*value));
        }
    }
    Value::Object(out)
}

/// `numberFrom(raw, whole)`.
fn number_from(raw: Option<&String>, whole: bool) -> Option<f64> {
    let raw = raw?;
    if trim(raw).is_empty() {
        return None;
    }
    let value = openmausbot_runtime::js::to_number(raw)?;
    (value.is_finite() && value >= 0.0 && (!whole || value.fract() == 0.0)).then_some(value)
}

/// `capsFromEnv(env)`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EnvCaps {
    pub stops: Option<CapStops>,
    pub server: Limits,
}

pub fn caps_from_env(env: &HashMap<String, String>) -> EnvCaps {
    let mut server: Limits = [None; 4];
    for (slot, field) in server.iter_mut().zip(&CAP_FIELDS) {
        *slot = number_from(env.get(field.env), field.unit == Unit::Tokens);
    }
    let stops = env
        .get(CAP_STOPS_ENV)
        .map(|raw| trim(raw).to_lowercase())
        .and_then(|stops| CapStops::from_name(&stops));
    EnvCaps { stops, server }
}

/// `effectiveCaps(saved, env)`.
#[derive(Debug, Clone)]
pub struct Effective {
    pub stops: CapStops,
    pub server: Limits,
    pub bots: Vec<(String, Limits)>,
}

pub fn effective_caps(saved: Option<&UsageCapsConfig>, env: &EnvCaps) -> Effective {
    let mut server = saved
        .and_then(|saved| saved.server.as_ref())
        .map_or([None; 4], limits_of);
    for (slot, from_env) in server.iter_mut().zip(env.server) {
        if from_env.is_some() {
            *slot = from_env;
        }
    }
    Effective {
        stops: env
            .stops
            .or_else(|| saved.and_then(|saved| saved.stops))
            .unwrap_or(CapStops::Unattended),
        server,
        bots: saved
            .and_then(|saved| saved.bots.as_ref())
            .map(|bots| {
                bots.iter()
                    .map(|(id, limits)| (id.clone(), limits_of(limits)))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// `Used`: dollars and tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Used {
    pub usd: f64,
    pub tokens: f64,
}

/// `Record<CapPeriod, Used>`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Periods {
    pub day: Used,
    pub month: Used,
}

impl Periods {
    fn of(&self, period: Period) -> Used {
        match period {
            Period::Day => self.day,
            Period::Month => self.month,
        }
    }
}

/// `UsageTotals`.
#[derive(Debug, Clone, Default)]
pub struct Totals {
    pub server: Periods,
    pub bots: Vec<(String, Periods)>,
}

/// `positive(value)`.
fn positive(value: Option<&Value>) -> f64 {
    match value.and_then(Value::as_f64) {
        Some(n) if n.is_finite() && n > 0.0 => n,
        _ => 0.0,
    }
}

/// `capTokens(row)`: fresh input plus output.
pub fn cap_tokens(row: &Map<String, Value>) -> f64 {
    let input = positive(row.get("input"));
    (input - positive(row.get("cachedInput")).min(input)).max(0.0) + positive(row.get("output"))
}

/// `dayKey(now)`.
pub fn day_key(now: i64) -> String {
    iso(now)[..10].to_owned()
}

/// `monthKeyOf(now)`.
pub fn month_key_of(now: i64) -> String {
    iso(now)[..7].to_owned()
}

/// `periodEnd(period, now)`: when the period holding `now` rolls over, in UTC.
pub fn period_end(period: Period, now: i64) -> i64 {
    let (year, month, day) = usage_ledger::civil(now);
    match period {
        Period::Day => js_date::utc(year, month - 1, day, 0, 0, 0, 0) + DAY_MS,
        Period::Month => js_date::utc(year, month, 1, 0, 0, 0, 0),
    }
}

/// `usageTotals(dataDir, now)`: the whole lines of this month's file, counted. `Err` names what is
/// not ported.
pub fn usage_totals(data_dir: &Path, now: i64) -> Result<Totals, String> {
    if usage_ledger::unbooked(data_dir) {
        return Err(UNBOOKED_REFUSAL.to_owned());
    }
    let month = month_key_of(now);
    let day = day_key(now);
    let mut totals = Totals::default();
    let file = data_dir.join(DIR).join(format!("{}.jsonl", month_key(now)));
    let bytes = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(totals),
    };
    // A line still being written (after the last newline) is left for later.
    let end = bytes
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |at| at + 1);
    let text = String::from_utf8_lossy(&bytes[..end]);
    for line in text.split('\n') {
        if line.is_empty() {
            continue;
        }
        let Some(value) = usage_ledger::parse_line(line)? else {
            continue;
        };
        if !usage_ledger::is_usage_row(&value) {
            continue;
        }
        let Value::Object(row) = value else {
            continue;
        };
        let at = row.get("at").and_then(Value::as_str).unwrap_or("");
        if !at.starts_with(&month) {
            continue;
        }
        let bot_id = row.get("botId").and_then(Value::as_str).unwrap_or("");
        let used = Used {
            usd: positive(row.get("costUsd")),
            tokens: cap_tokens(&row),
        };
        let index = match totals.bots.iter().position(|(id, _)| id == bot_id) {
            Some(index) => index,
            None => {
                totals.bots.push((bot_id.to_owned(), Periods::default()));
                totals.bots.len() - 1
            }
        };
        let today = at.starts_with(&day);
        let bot = &mut totals.bots[index].1;
        for periods in [&mut totals.server, bot] {
            periods.month.usd += used.usd;
            periods.month.tokens += used.tokens;
            if today {
                periods.day.usd += used.usd;
                periods.day.tokens += used.tokens;
            }
        }
    }
    Ok(totals)
}

/// `measure(limit, used)`: `{ percent, warn, reached }`.
pub fn measure(limit: f64, used: f64) -> (f64, bool, bool) {
    let percent = round(used / limit * 100.0).min(999.0);
    (percent, percent >= CAP_WARN_PERCENT, used >= limit)
}

/// `CapState`.
#[derive(Debug, Clone, PartialEq)]
pub struct CapState {
    pub id: String,
    pub bot_id: Option<String>,
    pub period: Period,
    pub unit: Unit,
    pub limit: f64,
    pub used: f64,
    pub percent: f64,
    pub warn: bool,
    pub reached: bool,
    pub period_key: String,
    pub resets_at: i64,
}

impl CapState {
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".into(), Value::from(self.id.clone()));
        out.insert(
            "scope".into(),
            Value::from(if self.bot_id.is_some() {
                "bot"
            } else {
                "server"
            }),
        );
        if let Some(bot_id) = &self.bot_id
            && !bot_id.is_empty()
        {
            out.insert("botId".into(), Value::from(bot_id.clone()));
        }
        out.insert(
            "period".into(),
            Value::from(match self.period {
                Period::Day => "day",
                Period::Month => "month",
            }),
        );
        out.insert(
            "unit".into(),
            Value::from(match self.unit {
                Unit::Usd => "usd",
                Unit::Tokens => "tokens",
            }),
        );
        out.insert("limit".into(), number_value(self.limit));
        out.insert("used".into(), number_value(self.used));
        out.insert("percent".into(), number_value(self.percent));
        out.insert("warn".into(), Value::Bool(self.warn));
        out.insert("reached".into(), Value::Bool(self.reached));
        out.insert("periodKey".into(), Value::from(self.period_key.clone()));
        out.insert("resetsAt".into(), Value::from(self.resets_at));
        Value::Object(out)
    }
}

/// `statesOf(scope, botId, limits, used, now)`.
fn states_of(
    bot_id: Option<&str>,
    limits: &Limits,
    used: Option<&Periods>,
    now: i64,
) -> Vec<CapState> {
    let mut states = Vec::new();
    for (field, limit) in CAP_FIELDS.iter().zip(limits) {
        let Some(limit) = limit.filter(|limit| limit.is_finite() && *limit > 0.0) else {
            continue;
        };
        let spent = used.map_or(0.0, |used| {
            let used = used.of(field.period);
            match field.unit {
                Unit::Usd => used.usd,
                Unit::Tokens => used.tokens,
            }
        });
        let (percent, warn, reached) = measure(limit, spent);
        let scope = match bot_id {
            Some(id) => format!("bot:{id}"),
            None => "server".to_owned(),
        };
        states.push(CapState {
            id: format!(
                "{scope}:{}:{}",
                match field.period {
                    Period::Day => "day",
                    Period::Month => "month",
                },
                match field.unit {
                    Unit::Usd => "usd",
                    Unit::Tokens => "tokens",
                }
            ),
            bot_id: bot_id.map(str::to_owned),
            period: field.period,
            unit: field.unit,
            limit,
            used: spent,
            percent,
            warn,
            reached,
            period_key: match field.period {
                Period::Day => day_key(now),
                Period::Month => month_key_of(now),
            },
            resets_at: period_end(field.period, now),
        });
    }
    states
}

/// `capStates(saved, dataDir, now, env, botId)`: every cap that is set, with its use now.
pub fn cap_states(
    caps: &Effective,
    data_dir: &Path,
    now: i64,
    bot_id: Option<&str>,
) -> Result<Vec<CapState>, String> {
    let bots: Vec<&(String, Limits)> = caps
        .bots
        .iter()
        .filter(|(id, _)| bot_id.is_none_or(|wanted| id == wanted))
        .collect();
    if bots.is_empty() && !caps.server.iter().any(|value| value.unwrap_or(0.0) > 0.0) {
        return Ok(Vec::new());
    }
    let totals = usage_totals(data_dir, now)?;
    let mut states = states_of(None, &caps.server, Some(&totals.server), now);
    for (id, limits) in bots {
        let used = totals
            .bots
            .iter()
            .find(|(bot, _)| bot == id)
            .map(|(_, used)| used);
        states.extend(states_of(Some(id), limits, used, now));
    }
    Ok(states)
}

/// `blockingCap(states)`: of the reached caps, the one that resets last.
pub fn blocking_cap(states: &[CapState]) -> Option<&CapState> {
    states
        .iter()
        .fold(None, |blocking: Option<&CapState>, state| {
            if state.reached && blocking.is_none_or(|blocking| state.resets_at > blocking.resets_at)
            {
                Some(state)
            } else {
                blocking
            }
        })
}

/// A `serde_json` value as `JSON.parse` would have given it.
pub fn js_of(value: &Value) -> Js {
    match value {
        Value::Null => Js::Null,
        Value::Bool(flag) => Js::Bool(*flag),
        Value::Number(n) => Js::Num(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(text) => Js::Str(text.clone()),
        Value::Array(items) => Js::Arr(items.iter().map(js_of).collect()),
        Value::Object(map) => Js::Obj(
            map.iter()
                .map(|(key, item)| (key.clone(), js_of(item)))
                .collect(),
        ),
    }
}

/// `cfg.usageCaps` as `config.json` holds it now: none when it holds none. `Err` names what is
/// not ported.
pub fn saved_caps(data_dir: &Path) -> Result<Option<UsageCapsConfig>, String> {
    let file = crate::voice::read_config_file(data_dir)?;
    let Some(disk) = file.disk else {
        return Ok(None);
    };
    let Some(saved) = disk.get("usageCaps") else {
        return Ok(None);
    };
    parse_usage_caps(&js_of(saved)).map(Some).map_err(|_| {
        "a config.json whose usageCaps the config schema refuses, which makes the original ignore the whole file".to_owned()
    })
}

/// Where the caps are read: the place's folder and the environment the original's process holds.
pub struct CapPlace<'a> {
    pub data_dir: &'a Path,
    pub env: &'a HashMap<String, String>,
}

impl CapPlace<'_> {
    /// `usageCapGate.view()`: `UsageCapView`.
    pub fn view(&self, now: i64) -> Result<Value, String> {
        let saved = saved_caps(self.data_dir)?;
        let from_env = caps_from_env(self.env);
        let caps = effective_caps(saved.as_ref(), &from_env);
        let states = cap_states(&caps, self.data_dir, now, None)?;
        let server = saved
            .as_ref()
            .and_then(|saved| saved.server.as_ref())
            .map_or_else(|| json!({}), |server| limits_value(&limits_of(server)));
        let bots = saved
            .as_ref()
            .and_then(|saved| saved.bots.as_ref())
            .map_or_else(
                || json!({}),
                |bots| {
                    Value::Object(
                        bots.iter()
                            .map(|(id, limits)| (id.clone(), limits_value(&limits_of(limits))))
                            .collect(),
                    )
                },
            );
        let mut values = Map::new();
        if let Some(stops) = from_env.stops {
            values.insert("stops".into(), Value::from(stops.as_str()));
        }
        values.insert("server".into(), limits_value(&from_env.server));
        Ok(json!({
            "stops": caps.stops.as_str(),
            "savedStops": saved.as_ref().and_then(|saved| saved.stops).unwrap_or(CapStops::Unattended).as_str(),
            "server": server,
            "bots": bots,
            "env": {
                "stops": from_env.stops.is_some(),
                "server": CAP_FIELDS
                    .iter()
                    .zip(from_env.server)
                    .filter(|(_, value)| value.is_some())
                    .map(|(field, _)| Value::from(field.field))
                    .collect::<Vec<_>>(),
                "values": values,
            },
            "caps": states.iter().map(CapState::to_value).collect::<Vec<_>>(),
        }))
    }
}

/// `setLimits(limits)`: zero and empty mean no cap, so neither is kept.
pub fn set_limits(limits: Option<&CapLimits>) -> Limits {
    let mut kept = limits.map_or([None; 4], limits_of);
    for slot in &mut kept {
        *slot = slot.filter(|value| *value > 0.0);
    }
    kept
}

/// `saveConfig({ usageCaps })`: `config.json` gets the caps in place of the ones it held (and a
/// dated copy of what it held). `Err` names what is not ported.
pub fn save_caps(data_dir: &Path, caps: Value) -> Result<(), String> {
    save_config_key(data_dir, "usageCaps", caps)
}

/// `saveConfig({ [key]: value })` for a setting a save sets whole (`usageCaps`, `mcpServers`):
/// `config.json` gets the value in place of the one it held (and a dated copy of what it held).
/// `Err` names what is not ported.
pub fn save_config_key(data_dir: &Path, key: &str, value: Value) -> Result<(), String> {
    let file = crate::voice::read_config_file(data_dir)?;
    if !file.missing && file.disk.is_none() {
        return Err("saving to a config.json that is not a settings file".to_owned());
    }
    let mut disk = file.disk.unwrap_or_default();
    // A save rewrites these from what it reads, which is not ported.
    for unported in ["browserProfiles", "imageGen"] {
        if disk.contains_key(unported) {
            return Err(format!(
                "saving a config.json that has {unported}, which a save rewrites"
            ));
        }
    }
    disk.insert(key.into(), value);
    let whole = Value::Object(disk);
    if crate::live::has_index_keys(&whole) {
        return Err("saving a config.json with a key that is a number".to_owned());
    }
    let path = data_dir.join("config.json");
    std::fs::create_dir_all(data_dir).map_err(|error| error.to_string())?;
    if let Some(text) = &file.text {
        crate::config::write_config_backup(&path, text).map_err(|error| {
            format!("a config.json whose dated copy could not be kept ({error})")
        })?;
    }
    crate::store::write_atomic(&path, &crate::js::stringify_pretty_raw(&whole))
}

/// What a turn of `bot_id` that is about to start needs from the caps: `None` when it may start,
/// or the words of why it is refused as not ported. `person_waiting` is `Some(true)` for a
/// person's own line, `Some(false)` when nobody waits, `None` when this port cannot tell.
pub fn turn_refusal(
    place: &CapPlace<'_>,
    bot_id: &str,
    person_waiting: Option<bool>,
    now: i64,
) -> Option<String> {
    let saved = match saved_caps(place.data_dir) {
        Ok(saved) => saved,
        Err(what) => return Some(what),
    };
    let caps = effective_caps(saved.as_ref(), &caps_from_env(place.env));
    // `reachedCap`: a person's own line is stopped only by `everything`.
    if person_waiting == Some(true) && caps.stops != CapStops::Everything {
        return None;
    }
    match cap_states(&caps, place.data_dir, now, Some(bot_id)) {
        Ok(states) => blocking_cap(&states).map(|state| {
            format!(
                "a turn that the usage cap {} keeps from starting: its refusal and notice are not ported",
                state.id
            )
        }),
        Err(what) => Some(what),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_sets_caps_as_number_reads_them() {
        let env: HashMap<String, String> = [
            ("OMB_USAGE_CAP_DAILY_USD", " 2.5 "),
            ("OMB_USAGE_CAP_MONTHLY_USD", "abc"),
            ("OMB_USAGE_CAP_DAILY_TOKENS", "1.5"),
            ("OMB_USAGE_CAP_MONTHLY_TOKENS", "0x10"),
            ("OMB_USAGE_CAP_STOPS", " Everything "),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let caps = caps_from_env(&env);
        assert_eq!(caps.stops, Some(CapStops::Everything));
        assert_eq!(caps.server, [Some(2.5), None, None, Some(16.0)]);
    }

    #[test]
    fn a_period_ends_at_the_next_utc_midnight_or_month() {
        // 2026-12-31T10:00:00Z.
        let now = 1_798_711_200_000;
        assert_eq!(
            iso(period_end(Period::Day, now)),
            "2027-01-01T00:00:00.000Z"
        );
        assert_eq!(
            iso(period_end(Period::Month, now)),
            "2027-01-01T00:00:00.000Z"
        );
        assert_eq!(day_key(now), "2026-12-31");
        assert_eq!(month_key_of(now), "2026-12");
        assert_eq!(measure(10.0, 8.0), (80.0, true, false));
        assert_eq!(measure(3.0, 5000.0), (999.0, true, true));
    }
}
