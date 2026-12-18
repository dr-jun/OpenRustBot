//! Usage, spending caps, bursts and limit resets (features F32, F43, F44):
//! - `GET /api/usage`, `GET /api/usage.csv` (`server/routes/usage.ts`)
//! - `GET /api/usage/traces`, `GET /api/usage/traces/{id}` (the id is any segment of 1 to 600)
//! - `GET /api/usage/insights`
//! - `GET /api/usage/caps`, `PUT /api/usage/caps` (`server/routes/usage-caps.ts`)
//! - `GET /api/computers/usage` (`server/routes/computer-usage.ts`)
//! - `/api/bursts/{id}` and `/api/bursts/{id}/{run|cancel|retry|edit}`, any method
//!   (`server/routes/burst.ts`)
//! - `GET /api/limit-resets`, `POST /api/limit-resets/{release|continue|after-reset}`
//!   (`server/routes/limit-resets.ts`)
//!
//! On a personal server a usage row is read as it is (`privateRecords.usageRow` changes rows only
//! where conversations have audiences of their own, a Team Cloud), and a trace shows the
//! conversations the viewer may read (`VisibleSet.thread`).
//!
//! Not ported (each answered 501, never some other way):
//! - what [`crate::usage_ledger`], [`crate::usage_caps`], [`crate::usage_insights`] and
//!   [`crate::usage_trace`] list as not ported;
//! - `notBilled` for a period with a priced row: whether its engine is signed in with a
//!   subscription now is the engine registry's last status, which is not ported (F15);
//! - `GET /api/computers/usage` with a Boat account set up (it lists the provider's computers), or
//!   with a team computer registry (`team-computers.json`) present;
//! - a burst that is there: its card, and running, cancelling, retrying or editing it (the burst
//!   manager runs engine turns);
//! - the limit clock once an engine's plan usage can be read (a sign-in of a plan engine is found)
//!   or an engine is held (`limit-holds.json`); starting the continuation of a stopped turn, and
//!   moving an automation past a reset (both need the automations, F25).

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::js::{Obj, get_str, iso, now_ms, stringify_raw, trim, utf16_len};
use crate::turn::App;
use crate::usage_caps::{CapPlace, js_of, save_caps, set_limits};
use crate::usage_caps_config::parse_usage_caps;
use crate::usage_insights::{insight_read_range, summarize_insights, valid_time_zone};
use crate::usage_ledger::{
    GROUPINGS, GroupBy, day_stamp, not_billed_share, parse_usage_range, read_usage,
    summarize_usage, usage_csv,
};
use crate::usage_trace::{self, Detail, PAGE_MAX, TraceRead};
use crate::visibility::VisibleSet;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer, param, read_body_limited, refuse};

const RANGE_REFUSAL: &str =
    "from and to must be YYYY-MM-DD, from no later than to, at most a year apart";
const OWNER_ONLY: &str = "Only the owner of this server can see or change its usage caps.";
const CAPS_FALLBACK: &str = "Send stops (unattended or everything), server and bots, each cap a number of dollars or tokens.";
/// `readBody(req, 65_536)` of `PUT /api/usage/caps`.
pub(super) const CAPS_BODY_LIMIT_BYTES: usize = 65_536;
/// `readBody(req, 4096)` of the limit-reset routes.
pub(super) const LIMIT_BODY_LIMIT_BYTES: usize = 4096;
/// `USAGE_SPLITS` (`server/usage-ledger.ts:61`).
const SPLITS: [&str; 1] = ["model"];
/// `LIMIT_POLL_MS` (`server/limit-poll.ts:9`).
const LIMIT_POLL_MS: i64 = 5 * 60_000;
const BURST_GONE: &str = "That burst is gone.";

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/usage/caps",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("usage"), Seg::Lit("caps")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.usage_caps_get(&req)),
    },
    RouteSpec {
        label: "PUT /api/usage/caps",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("usage"), Seg::Lit("caps")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.usage_caps_put(&req)),
    },
    RouteSpec {
        label: "GET /api/usage/traces",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("usage"), Seg::Lit("traces")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.usage_traces(&req)),
    },
    RouteSpec {
        label: "GET /api/usage/traces/{id}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("usage"), Seg::Lit("traces"), Seg::Any(600)]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.usage_trace(&req, params[0])),
    },
    RouteSpec {
        label: "GET /api/usage/insights",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("usage"), Seg::Lit("insights")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.usage_insights(&req)),
    },
    RouteSpec {
        label: "GET /api/usage",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("usage")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.usage_summary(&req, false)),
    },
    RouteSpec {
        label: "GET /api/usage.csv",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("usage.csv")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.usage_summary(&req, true)),
    },
    RouteSpec {
        label: "GET /api/computers/usage",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("computers"), Seg::Lit("usage")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.computers_usage()),
    },
    RouteSpec {
        label: "ANY /api/bursts/{id}",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("bursts"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.burst(&req, params[0], None)),
    },
    RouteSpec {
        label: "ANY /api/bursts/{id}/run",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("bursts"), Seg::Id, Seg::Lit("run")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.burst(&req, params[0], Some("run"))),
    },
    RouteSpec {
        label: "ANY /api/bursts/{id}/cancel",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("bursts"), Seg::Id, Seg::Lit("cancel")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.burst(&req, params[0], Some("cancel"))),
    },
    RouteSpec {
        label: "ANY /api/bursts/{id}/retry",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("bursts"), Seg::Id, Seg::Lit("retry")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.burst(&req, params[0], Some("retry"))),
    },
    RouteSpec {
        label: "ANY /api/bursts/{id}/edit",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("bursts"), Seg::Id, Seg::Lit("edit")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.burst(&req, params[0], Some("edit"))),
    },
    RouteSpec {
        label: "GET /api/limit-resets",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("limit-resets")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.limit_resets_get(&req)),
    },
    RouteSpec {
        label: "POST /api/limit-resets/release",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("limit-resets"), Seg::Lit("release")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.limit_resets_release(&req)),
    },
    RouteSpec {
        label: "POST /api/limit-resets/continue",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("limit-resets"), Seg::Lit("continue")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.limit_resets_continue(&req)),
    },
    RouteSpec {
        label: "POST /api/limit-resets/after-reset",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("limit-resets"), Seg::Lit("after-reset")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.limit_resets_after_reset(&req)),
    },
];

/// `json(res, status, body)` after `res.setHeader("cache-control", cache)`.
fn json_with_cache(status: u16, body: &Value, cache: &str) -> Answer {
    Answer::Bytes {
        status,
        headers: vec![
            ("cache-control".to_owned(), cache.to_owned()),
            ("content-type".to_owned(), "application/json".to_owned()),
        ],
        body: stringify_raw(body).into_bytes(),
    }
}

fn no_store(status: u16, body: &Value) -> Answer {
    json_with_cache(status, body, "no-store")
}

/// `whole(raw, fallback, max)`: `/^\d{1,7}$/` no greater than `max`, or the fallback when absent.
fn whole(raw: Option<&str>, fallback: usize, max: usize) -> Option<usize> {
    let Some(raw) = raw else {
        return Some(fallback);
    };
    if raw.is_empty() || raw.len() > 7 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<usize>().ok().filter(|value| *value <= max)
}

/// The store's messages, for a trace root's title.
struct StoreMessages<'a> {
    store: &'a mut crate::store::Store,
}

impl TraceRead for StoreMessages<'_> {
    fn messages(&mut self, thread_id: &str) -> Result<Vec<Obj>, String> {
        self.store.messages_for(thread_id).cloned()
    }
}

/// `exactId(value)`: a string of 1 to 128 units that `trim()` leaves as it is.
fn exact_id(value: Option<&Value>) -> Option<&str> {
    let text = value?.as_str()?;
    (!text.is_empty() && utf16_len(text) <= 128 && trim(text) == text).then_some(text)
}

/// `text(value, max)`: a string that is not blank and no longer than `max` units, trimmed.
fn trimmed_text(value: Option<&Value>, max: usize) -> Option<&str> {
    let text = value?.as_str()?;
    (!trim(text).is_empty() && utf16_len(text) <= max).then(|| trim(text))
}

/// `body?.<key>` of a body read as JSON: only an object has keys.
fn field<'v>(body: &'v Value, key: &str) -> Option<&'v Value> {
    body.as_object().and_then(|object| object.get(key))
}

impl App {
    fn now_for_usage(&self) -> i64 {
        now_ms()
    }

    fn sees_thread(&self, req: &Incoming<'_>, thread_id: &str) -> bool {
        let store = self.store();
        VisibleSet::new(&store.bots, req.viewer.clone()).thread(thread_id, &store.bots)
    }

    pub(super) fn usage_traces(&self, req: &Incoming<'_>) -> Answer {
        let now = self.now_for_usage();
        let Some(range) = parse_usage_range(
            param(req.query, "from").as_deref(),
            param(req.query, "to").as_deref(),
            now,
        ) else {
            return refuse(400, RANGE_REFUSAL);
        };
        let offset = whole(param(req.query, "offset").as_deref(), 0, 10_000_000);
        let limit = whole(param(req.query, "limit").as_deref(), 50, PAGE_MAX as usize);
        let (Some(offset), Some(limit)) = (offset, limit.filter(|limit| *limit > 0)) else {
            return refuse(
                400,
                &format!("offset must be a whole number and limit 1 to {PAGE_MAX}"),
            );
        };
        let mut store = self.store();
        let visible = VisibleSet::new(&store.bots, req.viewer.clone());
        let bots = store.bots.clone();
        let sees = |thread_id: &str| visible.thread(thread_id, &bots);
        let mut read = StoreMessages { store: &mut store };
        match usage_trace::list(self.data_dir(), range, offset, limit, &sees, &mut read) {
            Ok(body) => no_store(200, &body),
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    pub(super) fn usage_trace(&self, req: &Incoming<'_>, raw_id: &str) -> Answer {
        let Some(id) = usage_trace::decode_uri_component(raw_id) else {
            return refuse(400, "not a trace id");
        };
        let around = param(req.query, "at");
        // `/^\d{10,14}$/`
        if around.as_deref().is_some_and(|at| {
            !(10..=14).contains(&at.len()) || !at.bytes().all(|b| b.is_ascii_digit())
        }) {
            return refuse(400, "at must be a time in milliseconds");
        }
        let around = around.and_then(|at| at.parse::<i64>().ok());
        let now = self.now_for_usage();
        let mut store = self.store();
        let visible = VisibleSet::new(&store.bots, req.viewer.clone());
        let bots = store.bots.clone();
        let sees = |thread_id: &str| visible.thread(thread_id, &bots);
        let mut read = StoreMessages { store: &mut store };
        match usage_trace::detail(self.data_dir(), &id, around, now, &sees, &mut read) {
            Ok(Detail::Found(body)) => no_store(200, &body),
            Ok(Detail::Missing) => no_store(404, &json!({ "error": "no such trace" })),
            Ok(Detail::Throws(reason)) | Err(reason) => Answer::NotPorted(reason),
        }
    }

    pub(super) fn usage_insights(&self, req: &Incoming<'_>) -> Answer {
        let from = param(req.query, "from");
        let to = param(req.query, "to");
        let range = parse_usage_range(from.as_deref(), to.as_deref(), self.now_for_usage());
        let (Some(_), Some(from), Some(to)) = (
            range,
            from.filter(|from| !from.is_empty()),
            to.filter(|to| !to.is_empty()),
        ) else {
            return refuse(400, RANGE_REFUSAL);
        };
        let zone = param(req.query, "tz").unwrap_or_else(|| "UTC".to_owned());
        let zone = match valid_time_zone(&zone) {
            Ok(Some(zone)) => zone,
            Ok(None) => return refuse(400, "tz must be an IANA time zone"),
            Err(reason) => return Answer::NotPorted(reason),
        };
        let answer = insight_read_range(&from, &to)
            .and_then(|range| read_usage(self.data_dir(), range))
            .and_then(|rows| summarize_insights(&rows, &from, &to, &zone));
        match answer {
            Ok(body) => no_store(200, &body),
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    pub(super) fn usage_summary(&self, req: &Incoming<'_>, csv: bool) -> Answer {
        let now = self.now_for_usage();
        let Some(range) = parse_usage_range(
            param(req.query, "from").as_deref(),
            param(req.query, "to").as_deref(),
            now,
        ) else {
            return refuse(400, RANGE_REFUSAL);
        };
        let rows = match read_usage(self.data_dir(), range) {
            Ok(rows) => rows,
            Err(reason) => return Answer::NotPorted(reason),
        };
        // `operatorPrices()`: prices need the `billing` entitlement, which a personal install has not.
        if csv {
            return Answer::Bytes {
                status: 200,
                headers: vec![
                    (
                        "content-type".to_owned(),
                        "text/csv; charset=utf-8".to_owned(),
                    ),
                    (
                        "content-disposition".to_owned(),
                        format!(
                            "attachment; filename=\"usage-{}-{}.csv\"",
                            day_stamp(range.from),
                            day_stamp(range.to)
                        ),
                    ),
                    ("cache-control".to_owned(), "no-store".to_owned()),
                ],
                body: usage_csv(&rows).into_bytes(),
            };
        }
        let requested = param(req.query, "groupBy").unwrap_or_else(|| "bot".to_owned());
        let Some(group_by) = GroupBy::from_name(&requested) else {
            let names: Vec<&str> = GROUPINGS.iter().map(|(name, _)| *name).collect();
            return refuse(400, &format!("groupBy must be one of {}", names.join(", ")));
        };
        let requested_split = param(req.query, "splitBy");
        if let Some(split) = requested_split.as_deref()
            && !SPLITS.contains(&split)
        {
            return refuse(
                400,
                &format!("splitBy must be one of {}", SPLITS.join(", ")),
            );
        }
        let split_by = requested_split
            .filter(|split| split != group_by.as_str())
            .and_then(|split| GroupBy::from_name(&split));
        let caps = if req.is_admin {
            match self.cap_place_view(now) {
                Ok(view) => view,
                Err(reason) => return Answer::NotPorted(reason),
            }
        } else {
            Value::Null
        };
        let not_billed = match not_billed_share(&rows, |_| {
            Err("whether an engine is signed in with a subscription now (the engine registry's last status) is not ported".to_owned())
        }) {
            Ok(value) => value,
            Err(reason) => return Answer::NotPorted(reason),
        };
        let (groups, total) = summarize_usage(&rows, group_by, split_by);
        let mut body = Map::new();
        body.insert("from".into(), Value::from(iso(range.from)));
        body.insert("to".into(), Value::from(iso(range.to)));
        body.insert("groupBy".into(), Value::from(group_by.as_str()));
        body.insert(
            "splitBy".into(),
            split_by.map_or(Value::Null, |split| Value::from(split.as_str())),
        );
        body.insert("groups".into(), groups);
        body.insert("total".into(), total);
        // `spendState(cfg)`: a monthly budget needs the `budgets` entitlement.
        body.insert("budget".into(), Value::Null);
        body.insert("caps".into(), caps);
        body.insert("notBilled".into(), not_billed);
        body.insert("billing".into(), Value::Null);
        no_store(200, &Value::Object(body))
    }

    fn cap_place_view(&self, now: i64) -> Result<Value, String> {
        let env = self.app_config().env().clone();
        CapPlace {
            data_dir: self.data_dir(),
            env: &env,
        }
        .view(now)
    }

    pub(super) fn usage_caps_get(&self, req: &Incoming<'_>) -> Answer {
        if !req.is_admin {
            return refuse(403, OWNER_ONLY);
        }
        match self.cap_place_view(self.now_for_usage()) {
            Ok(view) => no_store(200, &view),
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    pub(super) fn usage_caps_put(&self, req: &Incoming<'_>) -> Answer {
        if !req.is_admin {
            return refuse(403, OWNER_ONLY);
        }
        // `readBody(req, 65_536).catch(() => null)`: a body too large or not JSON is `null`.
        let body = match read_body_limited(req.body_slice(), CAPS_BODY_LIMIT_BYTES) {
            Ok(body) => body,
            Err(Answer::NotPorted(reason)) => return Answer::NotPorted(reason),
            Err(_) => Value::Null,
        };
        let parsed = match parse_usage_caps(&js_of(&body)) {
            Ok(parsed) => parsed,
            Err(issues) => {
                let said = issues.first().map_or_else(
                    || CAPS_FALLBACK.to_owned(),
                    |issue| {
                        let path = issue.path.join(".");
                        if path.is_empty() {
                            issue.message.clone()
                        } else {
                            format!("{path} {}", issue.message)
                        }
                    },
                );
                return no_store(400, &json!({ "error": said }));
            }
        };
        {
            let store = self.store();
            if let Some(unknown) = parsed
                .bots
                .iter()
                .flatten()
                .map(|(bot_id, _)| bot_id)
                .find(|bot_id| store.bot(bot_id).is_none())
            {
                return no_store(404, &json!({ "error": format!("No such bot: {unknown}") }));
            }
        }
        let mut bots = Map::new();
        for (bot_id, limits) in parsed.bots.iter().flatten() {
            let kept = set_limits(Some(limits));
            if kept.iter().any(Option::is_some) {
                bots.insert(bot_id.clone(), crate::usage_caps::limits_value(&kept));
            }
        }
        let caps = json!({
            "stops": parsed.stops.unwrap_or(crate::usage_caps_config::CapStops::Unattended).as_str(),
            "server": crate::usage_caps::limits_value(&set_limits(parsed.server.as_ref())),
            "bots": Value::Object(bots),
        });
        if let Err(reason) = save_caps(self.data_dir(), caps) {
            return Answer::NotPorted(reason);
        }
        match self.cap_place_view(self.now_for_usage()) {
            Ok(view) => no_store(200, &view),
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    pub(super) fn computers_usage(&self) -> Answer {
        if self.boat_configured {
            return Answer::NotPorted(
                "counting a Boat account's cloud computers (the provider's list) is not ported"
                    .to_owned(),
            );
        }
        if self
            .data_dir()
            .join("team-computers.json")
            .symlink_metadata()
            .is_ok()
        {
            return Answer::NotPorted(
                "reading a team computer registry (team-computers.json) is not ported".to_owned(),
            );
        }
        json_with_cache(
            200,
            &json!({ "cloudComputers": 0, "teamComputers": 0 }),
            "private, no-store",
        )
    }

    pub(super) fn burst(&self, req: &Incoming<'_>, id: &str, action: Option<&str>) -> Answer {
        let owner = match burst_owner(self.data_dir(), id) {
            Ok(owner) => owner,
            Err(reason) => return Answer::NotPorted(reason),
        };
        let Some(thread_id) = owner else {
            return refuse(404, BURST_GONE);
        };
        if !self.sees_thread(req, &thread_id) {
            return refuse(404, BURST_GONE);
        }
        match action {
            None if req.method != "GET" => refuse(405, "method not allowed"),
            Some(_) if req.method != "POST" => refuse(405, "method not allowed"),
            _ => Answer::NotPorted(
                "a burst's card and its run, cancel, retry and edit (the burst manager) are not ported"
                    .to_owned(),
            ),
        }
    }

    /// Whether the limit clock can answer here: no plan engine's sign-in to read usage with and
    /// no hold. `Err` names what is not ported.
    fn limit_clock_quiet(&self) -> Result<(), String> {
        if self.data_dir().join("limit-holds.json").exists() {
            return Err(
                "an engine held by its usage limit (limit-holds.json) is not ported".to_owned(),
            );
        }
        if crate::limit_clock::plan_sign_in_found(self) {
            return Err(
                "reading an engine's plan usage from its provider (the limit clock) is not ported"
                    .to_owned(),
            );
        }
        Ok(())
    }

    fn limit_report(&self, refresh: bool) -> Value {
        let checked_at =
            crate::limit_clock::checked_at(self.data_dir(), now_ms(), refresh, LIMIT_POLL_MS);
        json!({ "checkedAt": checked_at, "engines": [] })
    }

    pub(super) fn limit_resets_get(&self, req: &Incoming<'_>) -> Answer {
        if let Err(reason) = self.limit_clock_quiet() {
            return Answer::NotPorted(reason);
        }
        let refresh = param(req.query, "refresh").as_deref() == Some("1");
        no_store(200, &self.limit_report(refresh))
    }

    fn limit_body(req: &Incoming<'_>) -> Result<Value, Answer> {
        read_body_limited(req.body_slice(), LIMIT_BODY_LIMIT_BYTES)
    }

    pub(super) fn limit_resets_release(&self, req: &Incoming<'_>) -> Answer {
        let body = match Self::limit_body(req) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        if exact_id(field(&body, "engine")).is_none() {
            return refuse(400, "engine is required");
        }
        if let Err(reason) = self.limit_clock_quiet() {
            return Answer::NotPorted(reason);
        }
        // No engine is held, so `release` changes nothing.
        json_answer(200, self.limit_report(false))
    }

    pub(super) fn limit_resets_continue(&self, req: &Incoming<'_>) -> Answer {
        let body = match Self::limit_body(req) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let (Some(bot_id), Some(thread_id)) = (
            exact_id(field(&body, "botId")),
            exact_id(field(&body, "threadId")),
        ) else {
            return refuse(400, "botId and threadId are required");
        };
        let titled = {
            let store = self.store();
            store
                .bot(bot_id)
                .filter(|bot| !crate::js::truthy(bot.get("hidden")))
                .and_then(|_| store.task_by_thread(bot_id, thread_id))
                .is_some()
        };
        if !titled {
            return refuse(404, "no such conversation");
        }
        Answer::NotPorted(
            "continuing a stopped turn after its limit resets (an automation, F25) is not ported"
                .to_owned(),
        )
    }

    pub(super) fn limit_resets_after_reset(&self, req: &Incoming<'_>) -> Answer {
        let body = match Self::limit_body(req) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        if trimmed_text(field(&body, "routineId"), 200).is_none()
            || trimmed_text(field(&body, "engine"), 128).is_none()
        {
            return refuse(400, "routineId and engine are required");
        }
        if let Err(reason) = self.limit_clock_quiet() {
            return Answer::NotPorted(reason);
        }
        // No usage read and no hold: no engine's reset time is known.
        refuse(409, "That limit's reset time is not known yet.")
    }
}

/// `burst.owner(id)`: the thread of the burst `bursts.db` holds under `id`, if any.
fn burst_owner(data_dir: &Path, id: &str) -> Result<Option<String>, String> {
    use openmausbot_storage::rusqlite::{Connection, OpenFlags, OptionalExtension};
    let file = data_dir.join("bursts.db");
    if !file.exists() {
        return Ok(None);
    }
    let db = Connection::open_with_flags(&file, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("reading bursts.db: {error}"))?;
    let has_table: bool = db
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'bursts'",
            [],
            |_| Ok(true),
        )
        .optional()
        .map_err(|error| format!("reading bursts.db: {error}"))?
        .unwrap_or(false);
    if !has_table {
        return Ok(None);
    }
    let json: Option<String> = db
        .query_row("SELECT json FROM bursts WHERE id = ?", [id], |row| {
            row.get(0)
        })
        .optional()
        .map_err(|error| format!("reading bursts.db: {error}"))?;
    let Some(json) = json else {
        return Ok(None);
    };
    let record: Value = serde_json::from_str(&json)
        .map_err(|error| format!("a burst bursts.db holds that is not JSON: {error}"))?;
    match record
        .as_object()
        .and_then(|record| get_str(record, "threadId"))
    {
        Some(thread_id) => Ok(Some(thread_id.to_owned())),
        None => Err("a burst bursts.db holds with no thread".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_reads_the_original_s_numbers() {
        assert_eq!(whole(None, 50, 100), Some(50));
        assert_eq!(whole(Some("0"), 50, 100), Some(0));
        assert_eq!(whole(Some("100"), 50, 100), Some(100));
        assert_eq!(whole(Some("101"), 50, 100), None);
        assert_eq!(whole(Some(""), 50, 100), None);
        assert_eq!(whole(Some("12345678"), 50, 100_000_000), None);
        assert_eq!(whole(Some("-1"), 50, 100), None);
        assert_eq!(whole(Some("1.5"), 50, 100), None);
    }

    #[test]
    fn ids_are_taken_exactly_as_sent() {
        assert_eq!(exact_id(Some(&json!("claude"))), Some("claude"));
        assert_eq!(exact_id(Some(&json!(" claude"))), None);
        assert_eq!(exact_id(Some(&json!(""))), None);
        assert_eq!(exact_id(Some(&json!(1))), None);
        assert_eq!(exact_id(Some(&json!("x".repeat(129)))), None);
        assert_eq!(trimmed_text(Some(&json!("  r1 ")), 200), Some("r1"));
        assert_eq!(trimmed_text(Some(&json!("   ")), 200), None);
    }
}
