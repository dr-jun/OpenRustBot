//! Routine CRUD, wake hold, and routine-run routes (`server/index.ts`, `server/routines.ts`, F25):
//! - `GET /api/routines` (`?since=`, `?from=`, `?to=`, `?thread=`, `?history=`)
//! - `POST /api/routines`
//! - `GET /api/routines/wake`
//! - `POST /api/routines/{id}/run`
//! - `PATCH /api/routines/{id}`
//! - `DELETE /api/routines/{id}`
//! - `POST /api/routine-runs/seen-all`
//! - `POST /api/routine-runs/{id}/seen`
//! - `POST /api/routine-runs/{id}/cancel`
//!
//! Not ported (`501`, before mutating state):
//! - Triggering an existing routine run (`POST /api/routines/{id}/run` when the routine exists).
//! - Creating/updating a routine with a `cron` schedule expression (cron occurrence evaluation).
//! - Creating/updating a routine with `resultsThreadId` or `modelSelection` cross-engine checks.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use jiff::{Timestamp, Zoned};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::js::{Obj, get, get_str, now_ms};
use crate::store::write_atomic_mode;
use crate::turn::App;
use crate::visibility::VisibleSet;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer, param, read_body, refuse};

const NO_SUCH_ROUTINE: &str = "no such routine";
const NO_SUCH_ACTIVE_RUN: &str = "no such active run";
const UNREADABLE_MSG: &str =
    "Saved routines could not be read. Repair routines.json before changing them.";
const MAX_DATE_MS: i64 = 8_640_000_000_000_000;
const WAKE_HORIZON_MS: i64 = 60 * 60_000;
const NEWEST_RUNS_PER_AUTOMATION: usize = 5;
const MAX_ATTACHMENTS: usize = 50;
const INTERVAL_RESTRICTION_SEARCH_MS: i64 = 16 * 24 * 60 * 60_000;
const SEVEN_DAYS_MS: i64 = 7 * 24 * 60 * 60_000;

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/routines",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("routines")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_routines(&req)),
    },
    RouteSpec {
        label: "POST /api/routines",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("routines")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_routines(&req)),
    },
    RouteSpec {
        label: "GET /api/routines/wake",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("routines"), Seg::Lit("wake")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.get_routines_wake()),
    },
    RouteSpec {
        label: "POST /api/routines/{id}/run",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("routines"), Seg::Id, Seg::Lit("run")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _, p| app.post_routine_run(p[0])),
    },
    RouteSpec {
        label: "PATCH /api/routines/{id}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("routines"), Seg::Id]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.patch_routine(&req, p[0])),
    },
    RouteSpec {
        label: "DELETE /api/routines/{id}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("routines"), Seg::Id]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _, p| app.delete_routine(p[0])),
    },
    RouteSpec {
        label: "POST /api/routine-runs/seen-all",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("routine-runs"), Seg::Lit("seen-all")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.post_routine_runs_seen_all(&req)),
    },
    RouteSpec {
        label: "POST /api/routine-runs/{id}/seen",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("routine-runs"), Seg::Id, Seg::Lit("seen")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, p| app.post_routine_run_seen(p[0])),
    },
    RouteSpec {
        label: "POST /api/routine-runs/{id}/cancel",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("routine-runs"), Seg::Id, Seg::Lit("cancel")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _, p| app.post_routine_run_cancel(p[0])),
    },
];

enum RoutineErr {
    Status(u16, String),
    UserError { error: String, key: &'static str },
    NotPorted(String),
}

impl RoutineErr {
    fn into_answer(self) -> Answer {
        match self {
            Self::Status(code, msg) => refuse(code, &msg),
            Self::UserError { error, key } => {
                json_answer(500, json!({ "error": error, "errorKey": key }))
            }
            Self::NotPorted(reason) => Answer::NotPorted(reason),
        }
    }
}

struct RoutinesDisk {
    path: PathBuf,
    raw: Obj,
    routines: Vec<Obj>,
    runs: Vec<Obj>,
    unreadable: bool,
}

impl RoutinesDisk {
    fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("routines.json");
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Self {
                    path,
                    raw: Map::new(),
                    routines: Vec::new(),
                    runs: Vec::new(),
                    unreadable: false,
                };
            }
            Err(_) => {
                return Self {
                    path,
                    raw: Map::new(),
                    routines: Vec::new(),
                    runs: Vec::new(),
                    unreadable: true,
                };
            }
        };
        let parsed: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => {
                return Self {
                    path,
                    raw: Map::new(),
                    routines: Vec::new(),
                    runs: Vec::new(),
                    unreadable: true,
                };
            }
        };
        let Some(raw) = parsed.as_object().cloned() else {
            return Self {
                path,
                raw: Map::new(),
                routines: Vec::new(),
                runs: Vec::new(),
                unreadable: true,
            };
        };
        for key in [
            "routines",
            "runs",
            "routineRequestReceipts",
            "webhookRunReceipts",
        ] {
            if let Some(v) = raw.get(key)
                && !v.is_array()
            {
                return Self {
                    path,
                    raw: Map::new(),
                    routines: Vec::new(),
                    runs: Vec::new(),
                    unreadable: true,
                };
            }
        }
        let routines = raw
            .get("routines")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_object().cloned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let runs = raw
            .get("runs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_object().cloned())
                    .map(normalize_loaded_run)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Self {
            path,
            raw,
            routines,
            runs,
            unreadable: false,
        }
    }

    fn assert_writable(&self) -> Result<(), RoutineErr> {
        if self.unreadable {
            return Err(RoutineErr::Status(503, UNREADABLE_MSG.to_owned()));
        }
        Ok(())
    }

    fn save(&mut self) -> Result<(), RoutineErr> {
        self.assert_writable()?;
        self.raw.insert(
            "routines".to_owned(),
            Value::Array(self.routines.iter().cloned().map(Value::Object).collect()),
        );
        self.raw.insert(
            "runs".to_owned(),
            Value::Array(self.runs.iter().cloned().map(Value::Object).collect()),
        );
        let text = serde_json::to_string_pretty(&Value::Object(self.raw.clone()))
            .map_err(|e| RoutineErr::Status(500, e.to_string()))?;
        write_atomic_mode(&self.path, &text, 0o600)
            .map_err(|e| RoutineErr::Status(500, e.to_string()))
    }
}

impl App {
    /// Reads routines configured for `bot_id` from `<dataDir>/routines.json` (for `trigger_info`).
    pub(crate) fn list_routines_for_bot(&self, bot_id: &str) -> Vec<Value> {
        let disk = RoutinesDisk::load(self.data_dir());
        if disk.unreadable {
            return Vec::new();
        }
        disk.routines
            .into_iter()
            .filter(|routine| get_str(routine, "botId") == Some(bot_id))
            .map(Value::Object)
            .collect()
    }
}

fn normalize_loaded_run(mut run: Obj) -> Obj {
    if !run.contains_key("runOn") {
        run.insert("runOn".to_owned(), Value::String("maus".to_owned()));
    }
    if !run.contains_key("attachments") {
        run.insert("attachments".to_owned(), Value::Array(Vec::new()));
    }
    run
}

fn is_occurrence_run(run: &Obj) -> bool {
    let source = get_str(run, "triggerSource").unwrap_or_else(|| {
        if run.get("manual").and_then(Value::as_bool) == Some(true) {
            "manual"
        } else {
            "schedule"
        }
    });
    source == "schedule" && !run.contains_key("checkKey") && !run.contains_key("webhookId")
}

fn occurrences_for_routine(runs: &[Obj], routine_id: &str) -> Vec<Value> {
    let mut matched: Vec<&Obj> = runs
        .iter()
        .filter(|r| get_str(r, "routineId") == Some(routine_id) && is_occurrence_run(r))
        .collect();
    matched.sort_by(|a, b| {
        run_scheduled_for(b)
            .partial_cmp(&run_scheduled_for(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut out = Vec::with_capacity(matched.len());
    for run in matched {
        let status = run_status(run);
        let error_code = get_str(run, "errorCode");
        let busy_only = matches!(
            error_code,
            Some("routines.server.stillBusy" | "routines.server.busyTooLong")
        );
        let started_at = run.get("startedAt").and_then(Value::as_i64);
        let attempts: u64 = if started_at.is_none() || busy_only {
            0
        } else if run.contains_key("retried") && status != "queued" {
            2
        } else {
            1
        };
        let state = if status == "queued" {
            if attempts > 0 { "running" } else { "queued" }
        } else if matches!(status, "running" | "waiting") {
            "running"
        } else if status == "completed" {
            "ran"
        } else if let Some(skipped) = run.get("skipped").and_then(Value::as_object) {
            let behind = skipped.get("behind").and_then(Value::as_str).unwrap_or("");
            if behind.starts_with("down:") {
                "missed"
            } else {
                "skipped"
            }
        } else if attempts > 0 {
            "failed"
        } else if status == "cancelled" {
            "skipped"
        } else {
            "missed"
        };
        let reason: Option<&'static str> = if matches!(state, "queued" | "running" | "ran") {
            None
        } else if let Some(behind) = run
            .get("skipped")
            .and_then(Value::as_object)
            .and_then(|s| s.get("behind"))
            .and_then(Value::as_str)
        {
            Some(if behind.starts_with("late:") {
                "scheduler-late"
            } else if behind.starts_with("no-start:") {
                "computer-no-start"
            } else if behind.starts_with("down:cloud") {
                "cloud-down"
            } else if behind.starts_with("down:") {
                "computer-off"
            } else if behind.starts_with("restored:") {
                "restored"
            } else {
                "previous-run-active"
            })
        } else if matches!(
            error_code,
            Some("routines.server.busyTooLong" | "routines.server.stillBusy")
        ) {
            Some("bot-busy")
        } else if error_code == Some("routines.server.overLimit") {
            Some("run-limit")
        } else if error_code == Some("routines.server.restored") {
            Some("restored")
        } else if status == "cancelled" {
            Some("cancelled")
        } else if state == "failed" {
            Some("failed")
        } else {
            Some("not-started")
        };

        let mut occ = Map::new();
        occ.insert(
            "dueAt".to_owned(),
            run.get("scheduledFor").cloned().unwrap_or_else(|| json!(0)),
        );
        occ.insert("state".to_owned(), Value::String(state.to_owned()));
        if let Some(r) = reason {
            occ.insert("reason".to_owned(), Value::String(r.to_owned()));
        }
        occ.insert("attempts".to_owned(), Value::from(attempts));
        if attempts > 0
            && let Some(sa) = started_at
        {
            occ.insert("startedAt".to_owned(), Value::from(sa));
        }
        if matches!(state, "ran" | "failed" | "missed" | "skipped")
            && let Some(fa) = run.get("finishedAt")
        {
            occ.insert("endedAt".to_owned(), fa.clone());
        }
        let id = get_str(run, "id").unwrap_or("");
        occ.insert("runIds".to_owned(), json!([id]));
        out.push(Value::Object(occ));
    }
    out
}

fn is_active_status(status: &str) -> bool {
    matches!(status, "queued" | "running" | "waiting")
}

fn is_problem_status(status: &str) -> bool {
    matches!(status, "failed" | "missed")
}

fn run_scheduled_for(run: &Obj) -> f64 {
    run.get("scheduledFor")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

fn run_status(run: &Obj) -> &str {
    run.get("status").and_then(Value::as_str).unwrap_or("")
}

fn run_is_counted_skip(run: &Obj) -> bool {
    run.get("skipped")
        .and_then(Value::as_object)
        .is_some_and(|s| s.get("told").and_then(Value::as_bool) != Some(true))
}

fn routine_with_health(routine: &Obj, runs: &[Obj], now: i64) -> Value {
    let id = get_str(routine, "id").unwrap_or("");
    let mut visible = routine.clone();
    visible.remove("installedPackage");

    let mut routine_runs: Vec<&Obj> = runs
        .iter()
        .filter(|r| get_str(r, "routineId") == Some(id))
        .collect();
    routine_runs.sort_by(|a, b| {
        run_scheduled_for(b)
            .partial_cmp(&run_scheduled_for(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let outcomes: Vec<&Obj> = routine_runs
        .iter()
        .copied()
        .filter(|r| {
            let s = run_status(r);
            !is_active_status(s) && s != "cancelled" && !run_is_counted_skip(r)
        })
        .collect();
    let failure_streak = match outcomes.iter().position(|r| run_status(r) == "completed") {
        Some(idx) => idx,
        None => outcomes.len(),
    };
    if failure_streak > 0 {
        visible.insert("failureStreak".to_owned(), Value::from(failure_streak));
    }

    let cutoff = (now - SEVEN_DAYS_MS) as f64;
    let mut week_total = 0usize;
    let mut week_ok = 0usize;
    for r in &outcomes {
        let finished = r
            .get("finishedAt")
            .and_then(Value::as_f64)
            .unwrap_or_else(|| run_scheduled_for(r));
        if finished >= cutoff {
            week_total += 1;
            if run_status(r) == "completed" {
                week_ok += 1;
            }
        }
    }
    if week_total > 0 {
        visible.insert(
            "weekRuns".to_owned(),
            json!({ "ok": week_ok, "total": week_total }),
        );
    }

    Value::Object(visible)
}

fn routine_visible_to_viewer(app: &App, routine: &Obj, seen: &VisibleSet) -> bool {
    let store = app.store();
    let Some(bot_id) = get_str(routine, "botId") else {
        return false;
    };
    let Some(bot) = store.bot(bot_id) else {
        return true;
    };
    seen.bot(bot)
}

fn app_run_window(newest_first: Vec<Obj>, since: f64) -> Vec<Obj> {
    let mut reach: HashMap<String, (usize, bool)> = HashMap::new();
    let mut out = Vec::new();
    for run in newest_first {
        let rid = get_str(&run, "routineId").unwrap_or("").to_owned();
        let entry = reach.entry(rid).or_insert((0, false));
        let reached = entry.0 < NEWEST_RUNS_PER_AUTOMATION || !entry.1;
        entry.0 += 1;
        let status = run_status(&run);
        if status != "cancelled" && !is_active_status(status) && !is_problem_status(status) {
            entry.1 = true;
        }
        let keep = reached
            || run_scheduled_for(&run) >= since
            || is_active_status(status)
            || (is_problem_status(status) && run.get("seenAt").is_none());
        if keep {
            out.push(run);
        }
    }
    out
}

fn parse_query_f64(query: &str, name: &str) -> Option<f64> {
    let raw = param(query, name)?;
    if raw.is_empty() {
        return None;
    }
    let val = raw.parse::<f64>().ok()?;
    val.is_finite().then_some(val)
}

fn clock_minutes(value: &str) -> Option<u32> {
    let bytes = value.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return None;
    }
    let h: u32 = value[0..2].parse().ok()?;
    let m: u32 = value[3..5].parse().ok()?;
    if h <= 23 && m <= 59 {
        Some(h * 60 + m)
    } else {
        None
    }
}

fn clean_days(value: Option<&Value>) -> Vec<u8> {
    let all = vec![0, 1, 2, 3, 4, 5, 6];
    let Some(arr) = value.and_then(Value::as_array) else {
        return all;
    };
    let mut set = BTreeSet::new();
    for item in arr {
        if let Some(n) = item.as_i64()
            && (0..=6).contains(&n)
            && item.as_f64().is_some_and(|f| f.fract() == 0.0)
        {
            set.insert(n as u8);
        }
    }
    if set.is_empty() {
        all
    } else {
        set.into_iter().collect()
    }
}

fn clean_interval_weekdays(value: Option<&Value>) -> Result<Option<Vec<u8>>, String> {
    let Some(val) = value else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(arr) = val.as_array() else {
        return Err("Choose at least one valid interval day".to_owned());
    };
    if arr.is_empty() || arr.len() > 7 {
        return Err("Choose at least one valid interval day".to_owned());
    }
    let mut seen = BTreeSet::new();
    for item in arr {
        let Some(f) = item.as_f64() else {
            return Err("Interval days must be whole numbers from 0 to 6".to_owned());
        };
        if !f.is_finite() || f.fract() != 0.0 || !(0.0..=6.0).contains(&f) {
            return Err("Interval days must be whole numbers from 0 to 6".to_owned());
        }
        let d = f as u8;
        if !seen.insert(d) {
            return Err("Choose each interval day only once".to_owned());
        }
    }
    if seen.len() == 7 {
        Ok(None)
    } else {
        Ok(Some(seen.into_iter().collect()))
    }
}

fn clean_interval_window(
    value: Option<&Value>,
    every_minutes: u32,
) -> Result<Option<(String, String)>, String> {
    let Some(val) = value else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(obj) = val.as_object() else {
        return Err("Choose a valid interval time window".to_owned());
    };
    let start = obj.get("start").and_then(Value::as_str).unwrap_or("");
    let end = obj.get("end").and_then(Value::as_str).unwrap_or("");
    let (Some(sm), Some(em)) = (clock_minutes(start), clock_minutes(end)) else {
        return Err("Interval window times must use HH:MM".to_owned());
    };
    if sm >= em {
        return Err("Interval window must start before it ends on the same day".to_owned());
    }
    if em - sm < every_minutes {
        return Err("Interval window must be at least as long as the interval".to_owned());
    }
    Ok(Some((start.to_owned(), end.to_owned())))
}

fn clean_interval_ends_at(value: Option<&Value>, anchor_at: i64) -> Result<Option<i64>, String> {
    let Some(val) = value else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(f) = val.as_f64() else {
        return Err("Choose a valid interval end time after its start".to_owned());
    };
    if !f.is_finite() || f.fract() != 0.0 || f < (anchor_at as f64) || f > (MAX_DATE_MS as f64) {
        return Err("Choose a valid interval end time after its start".to_owned());
    }
    Ok(Some(f as i64))
}

fn clean_schedule(raw: Option<&Value>) -> Result<Value, RoutineErr> {
    let err = |m: &str| RoutineErr::Status(400, m.to_owned());
    let Some(obj) = raw.and_then(Value::as_object) else {
        return Err(err("Choose a supported schedule"));
    };
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "once" => {
            let at = obj
                .get("at")
                .and_then(js_number)
                .filter(|v| v.is_finite() && v.abs() <= MAX_DATE_MS as f64)
                .ok_or_else(|| err("Choose a valid date and time"))?;
            Ok(json!({ "type": "once", "at": at as i64 }))
        }
        "daily" => {
            let time = obj.get("time").and_then(Value::as_str).unwrap_or("");
            if clock_minutes(time).is_none() {
                return Err(err("Time must use HH:MM"));
            }
            let weekdays = clean_days(obj.get("weekdays"));
            Ok(json!({ "type": "daily", "time": time, "weekdays": weekdays }))
        }
        "interval" => {
            let em_f = obj
                .get("everyMinutes")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && v.fract() == 0.0 && (5.0..=1440.0).contains(v))
                .ok_or_else(|| err("Interval must be a whole number from 5 to 1440 minutes"))?;
            let every_minutes = em_f as u32;
            let anchor_f = obj
                .get("anchorAt")
                .and_then(Value::as_f64)
                .filter(|v| {
                    v.is_finite() && v.fract() == 0.0 && *v >= 0.0 && *v <= MAX_DATE_MS as f64
                })
                .ok_or_else(|| err("Choose a valid interval start time"))?;
            let anchor_at = anchor_f as i64;
            let weekdays = clean_interval_weekdays(obj.get("weekdays"))
                .map_err(|m| RoutineErr::Status(400, m))?;
            let window = clean_interval_window(obj.get("window"), every_minutes)
                .map_err(|m| RoutineErr::Status(400, m))?;
            let ends_at = clean_interval_ends_at(obj.get("endsAt"), anchor_at)
                .map_err(|m| RoutineErr::Status(400, m))?;
            let mut out = Map::new();
            out.insert("type".to_owned(), Value::String("interval".to_owned()));
            out.insert("everyMinutes".to_owned(), Value::from(every_minutes));
            out.insert("anchorAt".to_owned(), Value::from(anchor_at));
            if let Some(wd) = weekdays {
                out.insert("weekdays".to_owned(), json!(wd));
            }
            if let Some((start, end)) = window {
                out.insert("window".to_owned(), json!({ "start": start, "end": end }));
            }
            if let Some(ea) = ends_at {
                out.insert("endsAt".to_owned(), Value::from(ea));
            }
            Ok(Value::Object(out))
        }
        "limit_reset" => {
            let engine = obj
                .get("engine")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if engine.is_empty()
                || engine.len() > 128
                || !engine
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
            {
                return Err(err("Choose which AI's limit to wait for"));
            }
            let repeat = match obj.get("repeat") {
                None => "once",
                Some(Value::String(s)) if s == "once" || s == "every_reset" => s.as_str(),
                _ => return Err(err("Choose once or every reset")),
            };
            let at = obj
                .get("at")
                .and_then(Value::as_f64)
                .filter(|v| {
                    v.is_finite() && v.fract() == 0.0 && *v > 0.0 && *v <= MAX_DATE_MS as f64
                })
                .map(|v| Value::from(v as i64))
                .unwrap_or(Value::Null);
            Ok(json!({ "type": "limit_reset", "engine": engine, "repeat": repeat, "at": at }))
        }
        "cron" => Err(RoutineErr::NotPorted(
            "creating or editing a routine with a cron schedule".to_owned(),
        )),
        _ => Err(err("Choose a supported schedule")),
    }
}

fn js_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Some(0.0)
            } else {
                t.parse::<f64>().ok()
            }
        }
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Null => Some(0.0),
        _ => None,
    }
}

fn js_weekday_sun0(z: &Zoned) -> u8 {
    match z.weekday() {
        jiff::civil::Weekday::Sunday => 0,
        jiff::civil::Weekday::Monday => 1,
        jiff::civil::Weekday::Tuesday => 2,
        jiff::civil::Weekday::Wednesday => 3,
        jiff::civil::Weekday::Thursday => 4,
        jiff::civil::Weekday::Friday => 5,
        jiff::civil::Weekday::Saturday => 6,
    }
}

fn interval_allows(schedule: &Obj, at: i64) -> bool {
    if let Some(ends_at) = schedule.get("endsAt").and_then(Value::as_i64)
        && at > ends_at
    {
        return false;
    }
    let Ok(ts) = Timestamp::from_millisecond(at) else {
        return false;
    };
    let z = ts.to_zoned(jiff::tz::TimeZone::system());
    if let Some(wd_arr) = schedule.get("weekdays").and_then(Value::as_array) {
        let day = js_weekday_sun0(&z) as u64;
        if !wd_arr.iter().any(|v| v.as_u64() == Some(day)) {
            return false;
        }
    }
    if let Some(win) = schedule.get("window").and_then(Value::as_object) {
        let minute = (z.hour() as u32) * 60 + (z.minute() as u32);
        let start = win
            .get("start")
            .and_then(Value::as_str)
            .and_then(clock_minutes)
            .unwrap_or(0);
        let end = win
            .get("end")
            .and_then(Value::as_str)
            .and_then(clock_minutes)
            .unwrap_or(0);
        if minute < start || minute >= end {
            return false;
        }
    }
    true
}

fn next_occurrence(schedule: &Value, after: i64) -> Option<i64> {
    let obj = schedule.as_object()?;
    match obj.get("type").and_then(Value::as_str)? {
        "once" => {
            let at = obj.get("at")?.as_i64()?;
            (at > after).then_some(at)
        }
        "limit_reset" => {
            let at = obj.get("at")?.as_i64()?;
            (at > after).then_some(at)
        }
        "interval" => {
            let every_ms = obj.get("everyMinutes")?.as_i64()? * 60_000;
            let anchor_at = obj.get("anchorAt")?.as_i64()?;
            let mut candidate = if anchor_at > after {
                anchor_at
            } else {
                let elapsed = (after - anchor_at) / every_ms;
                anchor_at.checked_add((elapsed + 1).checked_mul(every_ms)?)?
            };
            if candidate > MAX_DATE_MS {
                return None;
            }
            let has_restrictions = obj.contains_key("weekdays")
                || obj.contains_key("window")
                || obj.contains_key("endsAt");
            if !has_restrictions {
                return Some(candidate);
            }
            let max_checked = (INTERVAL_RESTRICTION_SEARCH_MS / every_ms) + 2;
            for _ in 0..max_checked {
                if let Some(ends_at) = obj.get("endsAt").and_then(Value::as_i64)
                    && candidate > ends_at
                {
                    return None;
                }
                if interval_allows(obj, candidate) {
                    return Some(candidate);
                }
                candidate = candidate.checked_add(every_ms)?;
                if candidate > MAX_DATE_MS {
                    return None;
                }
            }
            None
        }
        "daily" => {
            let time = obj.get("time")?.as_str()?;
            let mins = clock_minutes(time)?;
            let hour = (mins / 60) as i8;
            let minute = (mins % 60) as i8;
            let weekdays = clean_days(obj.get("weekdays"));
            let ts = Timestamp::from_millisecond(after).ok()?;
            let tz = jiff::tz::TimeZone::system();
            let base = ts.to_zoned(tz.clone());
            for offset in 0..=8 {
                let date = base
                    .date()
                    .checked_add(jiff::Span::new().days(offset))
                    .ok()?;
                let dt = date.at(hour, minute, 0, 0);
                let z = dt.to_zoned(tz.clone()).ok()?;
                let ms = z.timestamp().as_millisecond();
                if ms > after && weekdays.contains(&js_weekday_sun0(&z)) {
                    return Some(ms);
                }
            }
            None
        }
        _ => None,
    }
}

fn initial_occurrence(schedule: &Value, now: i64) -> Option<i64> {
    let kind = schedule.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "once" || kind == "limit_reset" {
        return schedule.get("at").and_then(Value::as_i64);
    }
    next_occurrence(schedule, now)
}

fn runs_once(schedule: &Value) -> bool {
    match schedule.get("type").and_then(Value::as_str) {
        Some("once") => true,
        Some("limit_reset") => {
            schedule.get("repeat").and_then(Value::as_str) != Some("every_reset")
        }
        _ => false,
    }
}

fn clean_attachments(value: Option<&Value>) -> Result<Vec<Value>, RoutineErr> {
    let Some(val) = value else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = val.as_array() else {
        return Err(RoutineErr::Status(
            500,
            format!("Add no more than {MAX_ATTACHMENTS} attachments"),
        ));
    };
    if arr.len() > MAX_ATTACHMENTS {
        return Err(RoutineErr::Status(
            500,
            format!("Add no more than {MAX_ATTACHMENTS} attachments"),
        ));
    }
    let mut ids = HashSet::new();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err(RoutineErr::Status(
                500,
                "Choose a valid attachment".to_owned(),
            ));
        };
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let size = obj.get("size").and_then(Value::as_f64);
        if id.is_empty()
            || id.len() > 200
            || !matches!(kind, "file" | "image")
            || name.is_empty()
            || name.len() > 255
            || name.contains('\0')
            || path.is_empty()
            || path.len() > 4096
            || path.contains('\0')
            || !size.is_some_and(|s| s.is_finite() && s >= 0.0)
        {
            return Err(RoutineErr::Status(
                500,
                "Choose a valid attachment".to_owned(),
            ));
        }
        if !ids.insert(id.to_owned()) {
            return Err(RoutineErr::Status(
                500,
                "Each attachment must be unique".to_owned(),
            ));
        }
        out.push(json!({
            "id": id,
            "kind": kind,
            "name": name,
            "path": path,
            "size": size.unwrap_or(0.0),
        }));
    }
    Ok(out)
}

fn clean_timeout_minutes(value: Option<&Value>) -> Result<Option<i64>, RoutineErr> {
    let Some(val) = value else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(f) = val.as_f64() else {
        return Err(RoutineErr::Status(
            500,
            "Run limit must be a whole number from 5 to 1440 minutes".to_owned(),
        ));
    };
    if !f.is_finite() || f.fract() != 0.0 || !(5.0..=1440.0).contains(&f) {
        return Err(RoutineErr::Status(
            500,
            "Run limit must be a whole number from 5 to 1440 minutes".to_owned(),
        ));
    }
    Ok(Some(f as i64))
}

fn sanitize_routine_input(input: &Obj) -> Result<Obj, RoutineErr> {
    let str_field = |k: &str| match input.get(k) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let name: String = str_field("name").trim().chars().take(80).collect();
    let prompt: String = str_field("prompt").trim().chars().take(20_000).collect();
    let bot_id = str_field("botId").trim().to_owned();
    if name.is_empty() {
        return Err(RoutineErr::Status(
            500,
            "Give the routine a name".to_owned(),
        ));
    }
    if prompt.is_empty() {
        return Err(RoutineErr::Status(
            500,
            "Tell the bot what to do".to_owned(),
        ));
    }
    if bot_id.is_empty() {
        return Err(RoutineErr::Status(500, "Choose a bot".to_owned()));
    }
    let target = match input.get("target") {
        None | Some(Value::Null) => "bot",
        Some(Value::String(s)) if s == "bot" || s == "room-goal" => s.as_str(),
        _ => {
            return Err(RoutineErr::Status(
                500,
                "Choose a valid routine target".to_owned(),
            ));
        }
    };
    let group_id = input
        .get("groupId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let run_on = match input.get("runOn") {
        None | Some(Value::Null) => "maus",
        Some(Value::String(s)) if s == "maus" || s == "cloud" => s.as_str(),
        _ => {
            return Err(RoutineErr::Status(
                500,
                "Choose where this routine runs".to_owned(),
            ));
        }
    };
    let attachments = clean_attachments(input.get("attachments"))?;
    let timeout_minutes = clean_timeout_minutes(input.get("timeoutMinutes"))?;
    if target == "room-goal" && run_on == "cloud" {
        return Err(RoutineErr::Status(
            500,
            "Room goals can only run on this computer".to_owned(),
        ));
    }
    if target == "room-goal" && !attachments.is_empty() {
        return Err(RoutineErr::Status(
            500,
            "Room goals do not support attachments yet".to_owned(),
        ));
    }
    if run_on == "cloud" && !attachments.is_empty() {
        return Err(RoutineErr::Status(
            500,
            "Attachments can only run on this computer until cloud file staging is available"
                .to_owned(),
        ));
    }
    let continuity = input.get("continuity").and_then(Value::as_bool) == Some(true);
    let overlap = match input.get("overlap") {
        None => None,
        Some(Value::String(s)) if s == "skip" => Some("skip"),
        Some(Value::String(s)) if s == "queue" => Some("queue"),
        _ => {
            return Err(RoutineErr::Status(
                500,
                "Choose skip or queue for overlapping runs".to_owned(),
            ));
        }
    };
    if continuity && target == "room-goal" {
        return Err(RoutineErr::Status(
            500,
            "Room goals do not carry continuity yet".to_owned(),
        ));
    }
    let same_conversation = input.get("sameConversation").and_then(Value::as_bool) == Some(true);
    if same_conversation && target == "room-goal" {
        return Err(RoutineErr::Status(
            500,
            "Room goals do not keep one conversation".to_owned(),
        ));
    }
    if let Some(ms) = input.get("modelSelection")
        && !ms.is_null()
    {
        return Err(RoutineErr::NotPorted(
            "routine modelSelection validation".to_owned(),
        ));
    }
    if let Some(rt) = input.get("resultsThreadId")
        && !rt.is_null()
    {
        return Err(RoutineErr::NotPorted(
            "routine resultsThreadId allocation".to_owned(),
        ));
    }
    let schedule = clean_schedule(input.get("schedule"))?;
    if same_conversation && schedule.get("type").and_then(Value::as_str) == Some("limit_reset") {
        return Err(RoutineErr::Status(
            500,
            "A limit-reset routine already continues its conversation".to_owned(),
        ));
    }
    let checks = match input.get("checks") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) if arr.is_empty() => None,
        Some(Value::Array(arr)) => {
            let mut out_checks = Vec::new();
            let mut seen_checks = HashSet::new();
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(RoutineErr::UserError {
                        error: "Choose checks from calendar, mail and runs".to_owned(),
                        key: "serverError.routine.checks",
                    });
                };
                if !matches!(s, "calendar" | "mail" | "runs") || !seen_checks.insert(s) {
                    return Err(RoutineErr::UserError {
                        error: "Choose checks from calendar, mail and runs".to_owned(),
                        key: "serverError.routine.checks",
                    });
                }
                out_checks.push(Value::String(s.to_owned()));
            }
            if target != "bot" || runs_once(&schedule) {
                return Err(RoutineErr::UserError {
                    error: "Checks need a bot routine that repeats".to_owned(),
                    key: "serverError.routine.checksRepeat",
                });
            }
            Some(out_checks)
        }
        _ => {
            return Err(RoutineErr::UserError {
                error: "Choose checks from calendar, mail and runs".to_owned(),
                key: "serverError.routine.checks",
            });
        }
    };
    let access = match input.get("access") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s == "read-and-draft" => Some("read-and-draft"),
        _ => {
            return Err(RoutineErr::UserError {
                error: "Choose read-and-draft access or none".to_owned(),
                key: "serverError.routine.access",
            });
        }
    };
    let deliver = match input.get("deliver") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s == "brief" && target == "bot" => Some("brief"),
        _ => {
            return Err(RoutineErr::UserError {
                error: "Only a bot routine can deliver to the brief".to_owned(),
                key: "serverError.routine.deliver",
            });
        }
    };
    let dur_num = input
        .get("durationMinutes")
        .and_then(js_number)
        .filter(|v| v.is_finite() && *v != 0.0)
        .unwrap_or(30.0);
    let duration_minutes = (dur_num.round() as i64).clamp(5, 240);
    let enabled = input.get("enabled").and_then(Value::as_bool) != Some(false);
    let run_on_startup =
        input.get("runOnStartup").and_then(Value::as_bool) == Some(true) && !runs_once(&schedule);

    let mut clean = Map::new();
    clean.insert("name".to_owned(), Value::String(name));
    clean.insert("prompt".to_owned(), Value::String(prompt));
    clean.insert("target".to_owned(), Value::String(target.to_owned()));
    clean.insert("botId".to_owned(), Value::String(bot_id));
    if target == "room-goal" && !group_id.is_empty() {
        clean.insert("groupId".to_owned(), Value::String(group_id.to_owned()));
    }
    clean.insert("runOn".to_owned(), Value::String(run_on.to_owned()));
    clean.insert("enabled".to_owned(), Value::Bool(enabled));
    clean.insert("schedule".to_owned(), schedule);
    clean.insert("durationMinutes".to_owned(), Value::from(duration_minutes));
    if let Some(tm) = timeout_minutes {
        clean.insert("timeoutMinutes".to_owned(), Value::from(tm));
    }
    clean.insert("attachments".to_owned(), Value::Array(attachments));
    if continuity {
        clean.insert("continuity".to_owned(), Value::Bool(true));
    }
    if same_conversation {
        clean.insert("sameConversation".to_owned(), Value::Bool(true));
    }
    if overlap == Some("queue") {
        clean.insert("overlap".to_owned(), Value::String("queue".to_owned()));
    }
    if run_on_startup {
        clean.insert("runOnStartup".to_owned(), Value::Bool(true));
    }
    if let Some(c) = checks {
        clean.insert("checks".to_owned(), Value::Array(c));
    }
    if let Some(a) = access {
        clean.insert("access".to_owned(), Value::String(a.to_owned()));
    }
    if let Some(d) = deliver {
        clean.insert("deliver".to_owned(), Value::String(d.to_owned()));
    }
    Ok(clean)
}

fn merge_schedule_update(current: &Value, incoming: &Value) -> Value {
    let (Some(cur), Some(inc)) = (current.as_object(), incoming.as_object()) else {
        return incoming.clone();
    };
    if cur.get("type").and_then(Value::as_str) != Some("interval")
        || inc.get("type").and_then(Value::as_str) != Some("interval")
    {
        return incoming.clone();
    }
    let mut merged = inc.clone();
    for key in ["weekdays", "window", "endsAt"] {
        if !inc.contains_key(key)
            && let Some(v) = cur.get(key)
        {
            merged.insert(key.to_owned(), v.clone());
        }
    }
    Value::Object(merged)
}

fn wake_hold_of(routines: &[Obj], runs: &[Obj], now: i64) -> Value {
    let starts_later = |run: &Obj| -> bool {
        run_status(run) == "queued" && run.get("retryAt").and_then(Value::as_i64).unwrap_or(0) > now
    };
    if runs
        .iter()
        .any(|run| is_active_status(run_status(run)) && !starts_later(run))
    {
        return json!({ "hold": true, "reason": "running" });
    }
    let mut due_times: Vec<i64> = Vec::new();
    for r in routines {
        if r.get("enabled").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let has_checks = r
            .get("checks")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let at = if has_checks {
            r.get("wakeAt").and_then(Value::as_i64)
        } else {
            r.get("nextRunAt").and_then(Value::as_i64)
        };
        if let Some(t) = at
            && t <= now + WAKE_HORIZON_MS
        {
            due_times.push(t);
        }
    }
    for run in runs {
        if starts_later(run)
            && let Some(t) = run.get("retryAt").and_then(Value::as_i64)
            && t <= now + WAKE_HORIZON_MS
        {
            due_times.push(t);
        }
    }
    due_times.sort_unstable();
    match due_times.first() {
        Some(&at) => json!({ "hold": true, "reason": "due", "at": at }),
        None => json!({ "hold": false }),
    }
}

impl App {
    fn get_routines(&self, req: &Incoming<'_>) -> Answer {
        let disk = RoutinesDisk::load(self.data_dir());
        let seen = {
            let store = self.store();
            VisibleSet::new(&store.bots, req.viewer.clone())
        };
        let now = now_ms();
        let routines: Vec<Value> = disk
            .routines
            .iter()
            .filter(|r| routine_visible_to_viewer(self, r, &seen))
            .map(|r| routine_with_health(r, &disk.runs, now))
            .collect();

        let from = parse_query_f64(req.query, "from");
        let to = parse_query_f64(req.query, "to");
        let since = parse_query_f64(req.query, "since");
        let thread = param(req.query, "thread").filter(|s| !s.is_empty());

        let mut sorted_runs = disk.runs.clone();
        sorted_runs.sort_by(|a, b| {
            run_scheduled_for(b)
                .partial_cmp(&run_scheduled_for(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let windowed = if let Some(tid) = thread {
            sorted_runs
                .into_iter()
                .filter(|r| get_str(r, "threadId") == Some(tid.as_str()))
                .collect()
        } else if let Some(s) = since {
            app_run_window(sorted_runs, s)
        } else {
            sorted_runs
                .into_iter()
                .filter(|r| {
                    let sf = run_scheduled_for(r);
                    from.is_none_or(|f| sf >= f) && to.is_none_or(|t| sf <= t)
                })
                .collect()
        };
        let runs: Vec<Value> = windowed
            .into_iter()
            .filter(|r| routine_visible_to_viewer(self, r, &seen))
            .map(Value::Object)
            .collect();

        let mut out = Map::new();
        out.insert("routines".to_owned(), Value::Array(routines));
        out.insert("runs".to_owned(), Value::Array(runs));
        if let Some(history_id) = param(req.query, "history").filter(|s| !s.is_empty())
            && disk.routines.iter().any(|r| {
                get_str(r, "id") == Some(history_id.as_str())
                    && routine_visible_to_viewer(self, r, &seen)
            })
        {
            out.insert(
                "occurrences".to_owned(),
                Value::Array(occurrences_for_routine(&disk.runs, &history_id)),
            );
        }
        json_answer(200, Value::Object(out))
    }

    fn get_routines_wake(&self) -> Answer {
        if self.is_move_frozen() {
            return json_answer(200, json!({ "hold": false }));
        }
        let disk = RoutinesDisk::load(self.data_dir());
        json_answer(200, wake_hold_of(&disk.routines, &disk.runs, now_ms()))
    }

    fn post_routines(&self, req: &Incoming<'_>) -> Answer {
        let body = match read_body(req.body_slice()) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        let input_obj = body.as_object().cloned().unwrap_or_default();
        if let Some(bid) = input_obj.get("botId").and_then(Value::as_str) {
            let store = self.store();
            let seen = VisibleSet::new(&store.bots, req.viewer.clone());
            if let Some(bot) = store.bot(bid) {
                if get(bot, "home").is_some() {
                    let name = get_str(bot, "name").unwrap_or("This bot");
                    return refuse(409, &format!("{name} lives in another place."));
                }
                if !seen.bot(bot) {
                    return refuse(404, "no such bot");
                }
            }
        }
        let mut disk = RoutinesDisk::load(self.data_dir());
        if let Err(err) = disk.assert_writable() {
            return err.into_answer();
        }
        let clean = match sanitize_routine_input(&input_obj) {
            Ok(c) => c,
            Err(err) => return err.into_answer(),
        };
        let target = get_str(&clean, "target").unwrap_or("bot");
        let bot_id = get_str(&clean, "botId").unwrap_or("");
        {
            let store = self.store();
            let bot_ok = store.bot(bot_id).is_some();
            let group_ok = target != "room-goal" || get_str(&clean, "groupId").is_none();
            if !bot_ok || !group_ok {
                let msg = if target == "room-goal" {
                    "The assigned room or coordinator no longer exists"
                } else {
                    "The assigned bot no longer exists"
                };
                return refuse(500, msg);
            }
        }
        let now = now_ms();
        let enabled = clean.get("enabled").and_then(Value::as_bool) != Some(false);
        let schedule = clean.get("schedule").cloned().unwrap_or(Value::Null);
        let next_run_at = if enabled {
            initial_occurrence(&schedule, now)
        } else {
            None
        };
        if schedule.get("type").and_then(Value::as_str) == Some("interval")
            && enabled
            && next_run_at.is_none()
        {
            return refuse(
                500,
                "This interval has no future runs. Choose a later end date or turn it off.",
            );
        }
        let mut routine = Map::new();
        routine.insert("id".to_owned(), Value::String(Uuid::new_v4().to_string()));
        for (k, v) in clean {
            routine.insert(k, v);
        }
        routine.insert(
            "nextRunAt".to_owned(),
            next_run_at.map(Value::from).unwrap_or(Value::Null),
        );
        routine.insert("createdAt".to_owned(), Value::from(now));
        routine.insert("updatedAt".to_owned(), Value::from(now));
        disk.routines.insert(0, routine.clone());
        if let Err(err) = disk.save() {
            return err.into_answer();
        }
        let view = routine_with_health(&routine, &disk.runs, now);
        {
            let store = self.store();
            store.broadcast(json!({ "kind": "routine", "routine": view }));
        }
        json_answer(201, json!({ "routine": view }))
    }

    fn post_routine_run(&self, id: &str) -> Answer {
        let disk = RoutinesDisk::load(self.data_dir());
        if !disk.routines.iter().any(|r| get_str(r, "id") == Some(id)) {
            return refuse(404, NO_SUCH_ROUTINE);
        }
        Answer::NotPorted("starting a routine run via POST /api/routines/{id}/run".to_owned())
    }

    fn patch_routine(&self, req: &Incoming<'_>, id: &str) -> Answer {
        let body = match read_body(req.body_slice()) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        let patch = body.as_object().cloned().unwrap_or_default();
        let mut disk = RoutinesDisk::load(self.data_dir());
        if let Err(err) = disk.assert_writable() {
            return err.into_answer();
        }
        let Some(pos) = disk
            .routines
            .iter()
            .position(|r| get_str(r, "id") == Some(id))
        else {
            return refuse(404, NO_SUCH_ROUTINE);
        };
        let existing = disk.routines[pos].clone();
        let mut merged = Map::new();
        for key in [
            "name",
            "prompt",
            "target",
            "botId",
            "runOn",
            "enabled",
            "durationMinutes",
            "attachments",
            "continuity",
            "sameConversation",
            "runOnStartup",
        ] {
            if let Some(v) = patch.get(key).or_else(|| existing.get(key)) {
                merged.insert(key.to_owned(), v.clone());
            }
        }
        for key in [
            "groupId",
            "timeoutMinutes",
            "modelSelection",
            "overlap",
            "checks",
            "access",
            "deliver",
        ] {
            if patch.contains_key(key) {
                if let Some(v) = patch.get(key) {
                    merged.insert(key.to_owned(), v.clone());
                }
            } else if let Some(v) = existing.get(key) {
                merged.insert(key.to_owned(), v.clone());
            }
        }
        if let Some(incoming_sched) = patch.get("schedule") {
            let cur_sched = existing.get("schedule").unwrap_or(&Value::Null);
            merged.insert(
                "schedule".to_owned(),
                merge_schedule_update(cur_sched, incoming_sched),
            );
        } else if let Some(cur_sched) = existing.get("schedule") {
            merged.insert("schedule".to_owned(), cur_sched.clone());
        }
        let clean = match sanitize_routine_input(&merged) {
            Ok(c) => c,
            Err(err) => return err.into_answer(),
        };
        let target = get_str(&clean, "target").unwrap_or("bot");
        let bot_id = get_str(&clean, "botId").unwrap_or("");
        {
            let store = self.store();
            let bot_ok = store.bot(bot_id).is_some();
            let group_ok = target != "room-goal" || get_str(&clean, "groupId").is_none();
            if !bot_ok || !group_ok {
                let msg = if target == "room-goal" {
                    "The assigned room or coordinator no longer exists"
                } else {
                    "The assigned bot no longer exists"
                };
                return refuse(500, msg);
            }
        }
        let now = now_ms();
        let new_enabled = clean.get("enabled").and_then(Value::as_bool) != Some(false);
        let old_enabled = existing.get("enabled").and_then(Value::as_bool) != Some(false);
        let new_sched = clean.get("schedule").cloned().unwrap_or(Value::Null);
        let old_sched = existing.get("schedule").cloned().unwrap_or(Value::Null);
        let sched_changed = new_sched != old_sched;
        let enabled_changed = new_enabled != old_enabled;
        if enabled_changed
            && new_enabled
            && new_sched.get("type").and_then(Value::as_str) == Some("once")
            && new_sched.get("at").and_then(Value::as_i64).unwrap_or(0) <= now
        {
            return refuse(400, "Its time has passed. Edit it to pick a new time.");
        }
        let next_run_at = if !new_enabled {
            None
        } else if sched_changed || enabled_changed {
            initial_occurrence(&new_sched, now)
        } else {
            existing.get("nextRunAt").and_then(Value::as_i64)
        };
        if new_sched.get("type").and_then(Value::as_str) == Some("interval")
            && new_enabled
            && next_run_at.is_none()
        {
            return refuse(
                500,
                "This interval has no future runs. Choose a later end date or turn it off.",
            );
        }
        let old_updated = existing
            .get("updatedAt")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let updated_at = now.max(old_updated + 1);
        let mut updated = existing;
        for (k, v) in &clean {
            updated.insert(k.clone(), v.clone());
        }
        updated.insert(
            "nextRunAt".to_owned(),
            next_run_at.map(Value::from).unwrap_or(Value::Null),
        );
        updated.insert("updatedAt".to_owned(), Value::from(updated_at));
        if patch.contains_key("enabled") {
            updated.remove("heldFor");
        }
        for opt_key in [
            "continuity",
            "sameConversation",
            "modelSelection",
            "overlap",
            "runOnStartup",
            "access",
            "deliver",
            "timeoutMinutes",
        ] {
            if !clean.contains_key(opt_key) {
                updated.remove(opt_key);
            }
        }
        if !clean.contains_key("checks") {
            for k in [
                "checks",
                "checkedAt",
                "checkTrouble",
                "checkTroubleCode",
                "wakeAt",
            ] {
                updated.remove(k);
            }
        }
        disk.routines[pos] = updated.clone();
        if let Err(err) = disk.save() {
            return err.into_answer();
        }
        let view = routine_with_health(&updated, &disk.runs, now);
        {
            let store = self.store();
            store.broadcast(json!({ "kind": "routine", "routine": view }));
        }
        json_answer(200, json!({ "routine": view }))
    }

    fn delete_routine(&self, id: &str) -> Answer {
        let mut disk = RoutinesDisk::load(self.data_dir());
        if let Err(err) = disk.assert_writable() {
            return err.into_answer();
        }
        let Some(pos) = disk
            .routines
            .iter()
            .position(|r| get_str(r, "id") == Some(id))
        else {
            return refuse(404, NO_SUCH_ROUTINE);
        };
        disk.routines.remove(pos);
        let now = now_ms();
        let mut emitted_runs = Vec::new();
        for run in &mut disk.runs {
            if get_str(run, "routineId") != Some(id) {
                continue;
            }
            let status = run_status(run).to_owned();
            if is_active_status(&status) {
                run.insert("status".to_owned(), Value::String("cancelled".to_owned()));
                if get_str(run, "target") == Some("room-goal") {
                    run.insert("goalStatus".to_owned(), Value::String("stopped".to_owned()));
                }
                run.remove("attention");
                run.insert("finishedAt".to_owned(), Value::from(now));
                emitted_runs.push(Value::Object(run.clone()));
            } else if is_problem_status(&status) && run.get("seenAt").is_none() {
                run.insert("seenAt".to_owned(), Value::from(now));
                emitted_runs.push(Value::Object(run.clone()));
            }
        }
        if let Err(err) = disk.save() {
            return err.into_answer();
        }
        {
            let store = self.store();
            for run in emitted_runs {
                store.broadcast(json!({ "kind": "routine.run", "run": run }));
            }
            store.broadcast(json!({ "kind": "routine.deleted", "routineId": id }));
        }
        json_answer(200, json!({ "ok": true }))
    }

    fn post_routine_runs_seen_all(&self, req: &Incoming<'_>) -> Answer {
        let mut disk = RoutinesDisk::load(self.data_dir());
        let seen = {
            let store = self.store();
            VisibleSet::new(&store.bots, req.viewer.clone())
        };
        let now = now_ms();
        let mut updated = Vec::new();
        for run in &mut disk.runs {
            if run.get("seenAt").is_none()
                && is_problem_status(run_status(run))
                && routine_visible_to_viewer(self, run, &seen)
            {
                run.insert("seenAt".to_owned(), Value::from(now));
                updated.push(Value::Object(run.clone()));
            }
        }
        if !updated.is_empty() {
            if let Err(err) = disk.save() {
                return err.into_answer();
            }
            let store = self.store();
            for run in &updated {
                store.broadcast(json!({ "kind": "routine.run", "run": run }));
            }
        }
        json_answer(200, json!({ "runs": updated }))
    }

    fn post_routine_run_seen(&self, id: &str) -> Answer {
        let mut disk = RoutinesDisk::load(self.data_dir());
        let Some(run) = disk.runs.iter_mut().find(|r| get_str(r, "id") == Some(id)) else {
            return refuse(404, NO_SUCH_ACTIVE_RUN);
        };
        let mut changed = false;
        if run.get("seenAt").is_none() {
            run.insert("seenAt".to_owned(), Value::from(now_ms()));
            changed = true;
        }
        let out = Value::Object(run.clone());
        if changed {
            if let Err(err) = disk.save() {
                return err.into_answer();
            }
            let store = self.store();
            store.broadcast(json!({ "kind": "routine.run", "run": out }));
        }
        json_answer(200, json!({ "run": out }))
    }

    fn post_routine_run_cancel(&self, id: &str) -> Answer {
        let mut disk = RoutinesDisk::load(self.data_dir());
        let Some(run) = disk.runs.iter_mut().find(|r| get_str(r, "id") == Some(id)) else {
            return refuse(404, NO_SUCH_ACTIVE_RUN);
        };
        if !is_active_status(run_status(run)) {
            return refuse(404, NO_SUCH_ACTIVE_RUN);
        }
        run.insert("status".to_owned(), Value::String("cancelled".to_owned()));
        if get_str(run, "target") == Some("room-goal") {
            run.insert("goalStatus".to_owned(), Value::String("stopped".to_owned()));
        }
        run.remove("attention");
        run.insert("finishedAt".to_owned(), Value::from(now_ms()));
        let out = Value::Object(run.clone());
        if let Err(err) = disk.save() {
            return err.into_answer();
        }
        {
            let store = self.store();
            store.broadcast(json!({ "kind": "routine.run", "run": out }));
        }
        json_answer(200, json!({ "run": out }))
    }
}
