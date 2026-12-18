//! Bot Data panel HTTP routes (`server/data/routes.ts`, `server/data/sheet.ts`, F29):
//! - `GET /api/bots/{id}/data`
//! - `POST /api/bots/{id}/data/page`
//! - `POST /api/bots/{id}/data/run`
//! - `POST /api/bots/{id}/data/cancel`
//! - `POST /api/bots/{id}/data/export`
//! - `PATCH /api/bots/{id}/data/cards/{card}`
//! - `DELETE /api/bots/{id}/data/cards/{card}`
//! - `GET /api/bots/{id}/data/cards/{card}/image`
//! - `GET /api/bots/{id}/data/tables/{table}/stats`
//! - `GET /api/bots/{id}/data/tables/{table}/histogram`
//!
//! Every response carries `cache-control: no-store`, and every structured error is
//! `{"error":{"code":"...","message":"..."}}` (`dataErrorStatus`).
//!
//! Ported: bot lookup, `sheet.json` loading/persistence/broadcast (`GET /data` when no
//! `data.duckdb` exists yet, `POST /data/cancel`, `PATCH /data/cards/{c_N}`, `DELETE
//! /data/cards/{c_N}` when no DuckDB result table must be dropped), and full Zod 4 strict
//! validation of every request body and path/query parameter.
//!
//! Not ported (`Answer::NotPorted`, never approximated): live DuckDB catalog listing when
//! `data.duckdb` already exists, SQL query execution (`POST /data/run`), paging (`POST
//! /data/page`), table stats/histograms (`GET /data/tables/{table}/{stats,histogram}`),
//! exporting (`POST /data/export`), dropping a DuckDB result table on card delete, and
//! chart image rendering (`GET /data/cards/{card}/image`).

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::js::{iso, now_ms, stringify_raw};
use crate::memory_upkeep::json as js_json;
use crate::memory_upkeep::json::Js;
use crate::store::write_atomic_mode;
use crate::turn::App;
use crate::zod::{self, Issues, Number};

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, NO_SUCH_BOT, param};

const SHEET_FILE: &str = "sheet.json";
const DATA_DB_FILE: &str = "data.duckdb";
const DATA_BODY_LIMIT_BYTES: usize = 256_000;
const PAGE_SIZE_MAX: f64 = 1024.0;
const ANY: Seg = Seg::Any(4096);

const CHART_TYPES: &[&str] = &[
    "bar",
    "line",
    "area",
    "scatter",
    "histogram",
    "pie",
    "heatmap",
];
const CHART_AGGS: &[&str] = &["count", "sum", "avg", "min", "max", "median"];
const CHART_SORTS: &[&str] = &["x", "-x", "y", "-y"];
const CHART_TIME_UNITS: &[&str] = &["hour", "day", "week", "month", "quarter", "year"];
const SORT_DIRECTIONS: &[&str] = &["asc", "desc"];
const EXPORT_FORMATS: &[&str] = &["csv", "parquet", "xlsx", "png", "svg"];

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/bots/{id}/data",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("data")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.handle_bot_data(&req, params[0], &[])),
    },
    RouteSpec {
        label: "ANY /api/bots/{id}/data",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("data")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| app.handle_bot_data(&req, params[0], &[])),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/data/page",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("data"),
            Seg::Lit("page"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_bot_data(&req, params[0], &["page"])
        }),
    },
    RouteSpec {
        label: "ANY /api/bots/{id}/data/page",
        method: None,
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("data"),
            Seg::Lit("page"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_bot_data(&req, params[0], &["page"])
        }),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/data/cards/{card}/image",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("data"),
            Seg::Lit("cards"),
            ANY,
            Seg::Lit("image"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_bot_data(&req, params[0], &["cards", params[1], "image"])
        }),
    },
    RouteSpec {
        label: "ANY /api/bots/{id}/data/cards/{card}/image",
        method: None,
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("data"),
            Seg::Lit("cards"),
            ANY,
            Seg::Lit("image"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_bot_data(&req, params[0], &["cards", params[1], "image"])
        }),
    },
    RouteSpec {
        label: "ANY /api/bots/{id}/data/{action}",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("data"), ANY]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_bot_data(&req, params[0], &[params[1]])
        }),
    },
    RouteSpec {
        label: "ANY /api/bots/{id}/data/{a}/{b}",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("data"), ANY, ANY]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_bot_data(&req, params[0], &[params[1], params[2]])
        }),
    },
    RouteSpec {
        label: "ANY /api/bots/{id}/data/{a}/{b}/{c}",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("data"), ANY, ANY, ANY]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_bot_data(&req, params[0], &[params[1], params[2], params[3]])
        }),
    },
];

/// Cached per-bot `sheet.json` state (`DataSheetRegistry` in `server/data/sheet.ts`).
#[derive(Default)]
pub(crate) struct DataSheetRegistry {
    sheets: HashMap<String, StoredSheet>,
}

#[derive(Clone)]
struct StoredSheet {
    bot_id: String,
    cards: Vec<Value>,
    sources: Vec<Value>,
    updated_at: String,
    seq: u64,
}

impl StoredSheet {
    fn fresh(bot_id: &str) -> Self {
        Self {
            bot_id: bot_id.to_owned(),
            cards: Vec::new(),
            sources: Vec::new(),
            updated_at: iso(now_ms()),
            seq: 0,
        }
    }

    fn load(data_dir: &Path, bot_id: &str) -> Self {
        let path = data_dir.join("bots").join(bot_id).join(SHEET_FILE);
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::fresh(bot_id);
        };
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) else {
            return Self::fresh(bot_id);
        };
        if obj.get("version").and_then(Value::as_u64) != Some(1) {
            return Self::fresh(bot_id);
        }
        let Some(raw_cards) = obj.get("cards").and_then(Value::as_array) else {
            return Self::fresh(bot_id);
        };
        let Some(raw_sources) = obj.get("sources").and_then(Value::as_array) else {
            return Self::fresh(bot_id);
        };
        let now = iso(now_ms());
        let mut highest = 0u64;
        let mut cards = Vec::new();
        for item in raw_cards {
            let Some(mut map) = item.as_object().cloned() else {
                continue;
            };
            let Some(id) = map.get("id").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            if let Some(n) = card_seq(&id) {
                highest = highest.max(n);
            }
            if map.get("status").and_then(Value::as_str) == Some("running") {
                map.insert("status".into(), Value::String("failed".into()));
                map.insert(
                    "error".into(),
                    json!({
                        "code": "cancelled",
                        "message": "The server restarted while this ran."
                    }),
                );
                map.insert("updatedAt".into(), Value::String(now.clone()));
            }
            cards.push(Value::Object(map));
        }
        let sources = raw_sources
            .iter()
            .filter(|item| {
                item.as_object()
                    .and_then(|m| m.get("name"))
                    .and_then(Value::as_str)
                    .is_some()
            })
            .cloned()
            .collect();
        let updated_at = obj
            .get("updatedAt")
            .and_then(Value::as_str)
            .map_or_else(|| now.clone(), str::to_owned);
        let seq = obj
            .get("seq")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .max(highest);
        Self {
            bot_id: bot_id.to_owned(),
            cards,
            sources,
            updated_at,
            seq,
        }
    }

    fn public_value(&self) -> Value {
        json!({
            "version": 1,
            "botId": self.bot_id,
            "cards": self.cards,
            "sources": self.sources,
            "updatedAt": self.updated_at,
        })
    }

    fn persist(&self, data_dir: &Path) -> Result<(), String> {
        let dir = data_dir.join("bots").join(&self.bot_id);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        let stored = json!({
            "version": 1,
            "botId": self.bot_id,
            "cards": self.cards,
            "sources": self.sources,
            "updatedAt": self.updated_at,
            "seq": self.seq,
        });
        let text = serde_json::to_string_pretty(&stored).map_err(|e| e.to_string())?;
        write_atomic_mode(&dir.join(SHEET_FILE), &text, 0o600)
    }

    fn card(&self, id: &str) -> Option<&Value> {
        self.cards
            .iter()
            .find(|c| c.get("id").and_then(Value::as_str) == Some(id))
    }
}

impl DataSheetRegistry {
    fn get_or_load_mut(&mut self, data_dir: &Path, bot_id: &str) -> &mut StoredSheet {
        self.sheets
            .entry(bot_id.to_owned())
            .or_insert_with(|| StoredSheet::load(data_dir, bot_id))
    }

    /// Loads or returns the cached `sheet.json` snapshot (`version`, `botId`, `cards`, `sources`,
    /// `updatedAt`) for `bot_id`.
    pub(crate) fn snapshot(&mut self, data_dir: &Path, bot_id: &str) -> Value {
        self.get_or_load_mut(data_dir, bot_id).public_value()
    }
}

fn card_seq(id: &str) -> Option<u64> {
    let digits = id.strip_prefix("c_")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()
}

fn is_card_id(s: &str) -> bool {
    let Some(digits) = s.strip_prefix("c_") else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn no_store(status: u16, body: &Value) -> Answer {
    Answer::Bytes {
        status,
        headers: vec![
            ("cache-control".into(), "no-store".into()),
            ("content-type".into(), "application/json".into()),
        ],
        body: stringify_raw(body).into_bytes(),
    }
}

fn data_error_status(code: &str) -> u16 {
    match code {
        "invalid_input" => 400,
        "card_not_found" | "table_not_found" | "source_not_found" => 404,
        "write_refused" | "cancelled" => 409,
        "engine_unavailable" | "timeout" => 503,
        _ => 422,
    }
}

fn reply_error(code: &str, message: impl Into<String>) -> Answer {
    no_store(
        data_error_status(code),
        &json!({ "error": { "code": code, "message": message.into() } }),
    )
}

fn invalid_input(message: impl Into<String>) -> Answer {
    reply_error("invalid_input", message)
}

fn format_zod_issues(issues: &Issues) -> String {
    issues
        .list
        .iter()
        .map(|issue| {
            let path = if issue.path.is_empty() {
                "body".to_owned()
            } else {
                issue.path.join(".")
            };
            format!("{path}: {}", issue.message)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn parse_data_body(req: &Incoming<'_>) -> Result<Js, Answer> {
    let slice = req.body_slice();
    if slice.exceeds(DATA_BODY_LIMIT_BYTES) {
        return Err(invalid_input("body too large"));
    }
    let text = String::from_utf8_lossy(slice.bytes);
    if text.is_empty() {
        return Ok(Js::Obj(Vec::new()));
    }
    js_json::parse(&text).ok_or_else(|| invalid_input("invalid JSON body"))
}

fn check_string(
    value: Option<&Js>,
    min: Option<usize>,
    max: Option<usize>,
    issues: &mut Issues,
) -> Option<String> {
    let Some(Js::Str(s)) = value else {
        issues.say(zod::invalid_type("string", value));
        return None;
    };
    let len = zod::code_points(s);
    if let Some(lo) = min
        && len < lo
    {
        issues.say(zod::too_small("string", lo as f64, true));
    }
    if let Some(hi) = max
        && len > hi
    {
        issues.say(zod::too_big("string", hi as f64, true));
    }
    Some(s.clone())
}

fn check_card_id_field(value: Option<&Js>, issues: &mut Issues) -> Option<String> {
    let Some(Js::Str(s)) = value else {
        issues.say(zod::invalid_type("string", value));
        return None;
    };
    if !is_card_id(s) {
        issues.say(zod::no_match("/^c_\\d+$/"));
        return None;
    }
    Some(s.clone())
}

fn check_enum(value: Option<&Js>, allowed: &[&str], issues: &mut Issues) -> Option<String> {
    match value {
        Some(Js::Str(s)) if allowed.contains(&s.as_str()) => Some(s.clone()),
        _ => {
            issues.say(zod::invalid_option(allowed));
            None
        }
    }
}

fn check_bool(value: Option<&Js>, issues: &mut Issues) -> Option<bool> {
    match value {
        Some(Js::Bool(b)) => Some(*b),
        _ => {
            issues.say(zod::invalid_type("boolean", value));
            None
        }
    }
}

fn check_number(value: Option<&Js>, spec: Number, issues: &mut Issues) {
    for msg in spec.issues(value) {
        issues.say(msg);
    }
}

fn check_strict_unknown(entries: &[(String, Js)], known: &[&str], issues: &mut Issues) {
    let unknown = zod::unknown_keys(entries, known);
    if !unknown.is_empty() {
        issues.say(zod::unrecognized_keys(&unknown));
    }
}

fn validate_chart_spec(value: Option<&Js>, issues: &mut Issues) {
    let Some(Js::Obj(entries)) = value else {
        issues.say(zod::invalid_type("object", value));
        return;
    };
    issues.at("type", |i| {
        check_enum(zod::own(entries, "type"), CHART_TYPES, i);
    });
    issues.at("x", |i| {
        check_string(zod::own(entries, "x"), None, Some(200), i);
    });
    if let Some(v) = zod::own(entries, "y") {
        issues.at("y", |i| {
            check_string(Some(v), None, Some(200), i);
        });
    }
    if let Some(v) = zod::own(entries, "color") {
        issues.at("color", |i| {
            check_string(Some(v), None, Some(200), i);
        });
    }
    if let Some(v) = zod::own(entries, "agg") {
        issues.at("agg", |i| {
            check_enum(Some(v), CHART_AGGS, i);
        });
    }
    if let Some(v) = zod::own(entries, "sort") {
        issues.at("sort", |i| {
            check_enum(Some(v), CHART_SORTS, i);
        });
    }
    if let Some(v) = zod::own(entries, "limit") {
        issues.at("limit", |i| {
            check_number(
                Some(v),
                Number {
                    int: true,
                    min: Some((1.0, true)),
                    max: Some((1000.0, true)),
                },
                i,
            );
        });
    }
    if let Some(v) = zod::own(entries, "stack") {
        issues.at("stack", |i| {
            check_bool(Some(v), i);
        });
    }
    if let Some(v) = zod::own(entries, "timeUnit") {
        issues.at("timeUnit", |i| {
            check_enum(Some(v), CHART_TIME_UNITS, i);
        });
    }
    if let Some(v) = zod::own(entries, "bins") {
        issues.at("bins", |i| {
            check_number(
                Some(v),
                Number {
                    int: true,
                    min: Some((2.0, true)),
                    max: Some((500.0, true)),
                },
                i,
            );
        });
    }
    if let Some(v) = zod::own(entries, "size") {
        issues.at("size", |i| {
            check_string(Some(v), None, Some(200), i);
        });
    }
    check_strict_unknown(
        entries,
        &[
            "type", "x", "y", "color", "agg", "sort", "limit", "stack", "timeUnit", "bins", "size",
        ],
        issues,
    );
}

struct PageInput {
    table: Option<String>,
    card_id: Option<String>,
}

fn validate_page_body(raw: &Js) -> Result<PageInput, Answer> {
    let mut issues = Issues::new();
    let Js::Obj(entries) = raw else {
        issues.say(zod::invalid_type("object", Some(raw)));
        return Err(invalid_input(format_zod_issues(&issues)));
    };
    let table = zod::own(entries, "table")
        .and_then(|v| issues.at("table", |i| check_string(Some(v), Some(1), Some(300), i)));
    let card_id = zod::own(entries, "cardId")
        .and_then(|v| issues.at("cardId", |i| check_card_id_field(Some(v), i)));
    issues.at("offset", |i| {
        check_number(
            zod::own(entries, "offset"),
            Number {
                int: true,
                min: Some((0.0, true)),
                max: None,
            },
            i,
        );
    });
    issues.at("limit", |i| {
        check_number(
            zod::own(entries, "limit"),
            Number {
                int: true,
                min: Some((1.0, true)),
                max: Some((PAGE_SIZE_MAX, true)),
            },
            i,
        );
    });
    if let Some(v) = zod::own(entries, "sort") {
        issues.at("sort", |i| {
            let Js::Obj(sort_entries) = v else {
                i.say(zod::invalid_type("object", Some(v)));
                return;
            };
            i.at("column", |ci| {
                check_string(zod::own(sort_entries, "column"), None, Some(300), ci);
            });
            i.at("direction", |di| {
                check_enum(zod::own(sort_entries, "direction"), SORT_DIRECTIONS, di);
            });
            check_strict_unknown(sort_entries, &["column", "direction"], i);
        });
    }
    if let Some(v) = zod::own(entries, "filter") {
        issues.at("filter", |i| {
            check_string(Some(v), None, Some(200), i);
        });
    }
    if let Some(v) = zod::own(entries, "filterColumn") {
        issues.at("filterColumn", |i| {
            check_string(Some(v), Some(1), Some(300), i);
        });
    }
    check_strict_unknown(
        entries,
        &[
            "table",
            "cardId",
            "offset",
            "limit",
            "sort",
            "filter",
            "filterColumn",
        ],
        &mut issues,
    );
    if !issues.list.is_empty() {
        return Err(invalid_input(format_zod_issues(&issues)));
    }
    Ok(PageInput { table, card_id })
}

fn validate_run_body(raw: &Js) -> Result<(), Answer> {
    let mut issues = Issues::new();
    let Js::Obj(entries) = raw else {
        issues.say(zod::invalid_type("object", Some(raw)));
        return Err(invalid_input(format_zod_issues(&issues)));
    };
    issues.at("sql", |i| {
        check_string(zod::own(entries, "sql"), None, Some(100_000), i);
    });
    if let Some(v) = zod::own(entries, "cardId") {
        issues.at("cardId", |i| {
            check_card_id_field(Some(v), i);
        });
    }
    if let Some(v) = zod::own(entries, "title") {
        issues.at("title", |i| {
            check_string(Some(v), None, Some(200), i);
        });
    }
    if let Some(v) = zod::own(entries, "chart") {
        issues.at("chart", |i| validate_chart_spec(Some(v), i));
    }
    if let Some(v) = zod::own(entries, "vegaLite") {
        issues.at("vegaLite", |i| {
            if !matches!(v, Js::Obj(_)) {
                i.say(zod::invalid_type("record", Some(v)));
            }
        });
    }
    if let Some(v) = zod::own(entries, "live") {
        issues.at("live", |i| {
            check_bool(Some(v), i);
        });
    }
    check_strict_unknown(
        entries,
        &["sql", "cardId", "title", "chart", "vegaLite", "live"],
        &mut issues,
    );
    if !issues.list.is_empty() {
        return Err(invalid_input(format_zod_issues(&issues)));
    }
    Ok(())
}

fn validate_cancel_body(raw: &Js) -> Result<String, Answer> {
    let mut issues = Issues::new();
    let Js::Obj(entries) = raw else {
        issues.say(zod::invalid_type("object", Some(raw)));
        return Err(invalid_input(format_zod_issues(&issues)));
    };
    let card_id = issues.at("cardId", |i| {
        check_card_id_field(zod::own(entries, "cardId"), i)
    });
    check_strict_unknown(entries, &["cardId"], &mut issues);
    if !issues.list.is_empty() {
        return Err(invalid_input(format_zod_issues(&issues)));
    }
    Ok(card_id.unwrap_or_default())
}

struct CardPatch {
    title: Option<String>,
    pinned: Option<bool>,
}

fn validate_card_patch(raw: &Js) -> Result<CardPatch, Answer> {
    let mut issues = Issues::new();
    let Js::Obj(entries) = raw else {
        issues.say(zod::invalid_type("object", Some(raw)));
        return Err(invalid_input(format_zod_issues(&issues)));
    };
    let title = zod::own(entries, "title")
        .and_then(|v| issues.at("title", |i| check_string(Some(v), Some(1), Some(200), i)));
    let pinned =
        zod::own(entries, "pinned").and_then(|v| issues.at("pinned", |i| check_bool(Some(v), i)));
    check_strict_unknown(entries, &["title", "pinned"], &mut issues);
    if !issues.list.is_empty() {
        return Err(invalid_input(format_zod_issues(&issues)));
    }
    Ok(CardPatch { title, pinned })
}

fn validate_export_body(raw: &Js) -> Result<(), Answer> {
    let mut issues = Issues::new();
    let Js::Obj(entries) = raw else {
        issues.say(zod::invalid_type("object", Some(raw)));
        return Err(invalid_input(format_zod_issues(&issues)));
    };
    if let Some(v) = zod::own(entries, "cardId") {
        issues.at("cardId", |i| {
            check_card_id_field(Some(v), i);
        });
    }
    if let Some(v) = zod::own(entries, "table") {
        issues.at("table", |i| {
            check_string(Some(v), Some(1), Some(300), i);
        });
    }
    issues.at("format", |i| {
        check_enum(zod::own(entries, "format"), EXPORT_FORMATS, i);
    });
    check_strict_unknown(entries, &["cardId", "table", "format"], &mut issues);
    if !issues.list.is_empty() {
        return Err(invalid_input(format_zod_issues(&issues)));
    }
    Ok(())
}

fn bot_has_duckdb(data_dir: &Path, bot_id: &str) -> bool {
    data_dir
        .join("bots")
        .join(bot_id)
        .join(DATA_DB_FILE)
        .exists()
}

impl App {
    pub(super) fn handle_bot_data(
        &self,
        req: &Incoming<'_>,
        bot_id: &str,
        rest: &[&str],
    ) -> Answer {
        let bot_exists = self.store().bot(bot_id).is_some();
        if !bot_exists {
            return reply_error("source_not_found", NO_SUCH_BOT);
        }
        let data_dir = self.data_dir();
        match (req.method, rest) {
            ("GET", []) => {
                if bot_has_duckdb(data_dir, bot_id) {
                    return Answer::NotPorted(
                        "listing tables from an existing DuckDB database (F29)".into(),
                    );
                }
                let mut reg = self.data_sheets();
                let sheet = reg.get_or_load_mut(data_dir, bot_id).public_value();
                no_store(200, &json!({ "sheet": sheet, "tables": [] }))
            }
            ("POST", ["page"]) => {
                let raw = match parse_data_body(req) {
                    Ok(v) => v,
                    Err(ans) => return ans,
                };
                let input = match validate_page_body(&raw) {
                    Ok(v) => v,
                    Err(ans) => return ans,
                };
                if input.table.is_some() == input.card_id.is_some() {
                    return invalid_input("Give exactly one of table or cardId.");
                }
                if let Some(cid) = input.card_id {
                    let mut reg = self.data_sheets();
                    let sheet = reg.get_or_load_mut(data_dir, bot_id);
                    let Some(card) = sheet.card(&cid) else {
                        return reply_error(
                            "card_not_found",
                            format!("No card {cid} on the sheet."),
                        );
                    };
                    let has_result = card
                        .get("result")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty());
                    if !has_result {
                        let suffix = card
                            .get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str)
                            .map_or_else(|| ".".to_owned(), |m| format!(": {m}"));
                        return invalid_input(format!("{cid} has no result to page{suffix}"));
                    }
                }
                Answer::NotPorted("DuckDB data paging (F29)".into())
            }
            ("POST", ["run"]) => {
                let raw = match parse_data_body(req) {
                    Ok(v) => v,
                    Err(ans) => return ans,
                };
                if let Err(ans) = validate_run_body(&raw) {
                    return ans;
                }
                Answer::NotPorted("DuckDB SQL query execution (F29)".into())
            }
            ("POST", ["cancel"]) => {
                let raw = match parse_data_body(req) {
                    Ok(v) => v,
                    Err(ans) => return ans,
                };
                let cid = match validate_cancel_body(&raw) {
                    Ok(v) => v,
                    Err(ans) => return ans,
                };
                let mut reg = self.data_sheets();
                let sheet = reg.get_or_load_mut(data_dir, bot_id);
                let Some(card) = sheet.card(&cid).cloned() else {
                    return reply_error("card_not_found", format!("No card {cid} on the sheet."));
                };
                no_store(200, &json!({ "card": card }))
            }
            ("POST", ["export"]) => {
                let raw = match parse_data_body(req) {
                    Ok(v) => v,
                    Err(ans) => return ans,
                };
                if let Err(ans) = validate_export_body(&raw) {
                    return ans;
                }
                Answer::NotPorted("DuckDB data export (F29)".into())
            }
            ("PATCH", ["cards", card_id]) if is_card_id(card_id) => {
                let raw = match parse_data_body(req) {
                    Ok(v) => v,
                    Err(ans) => return ans,
                };
                let patch = match validate_card_patch(&raw) {
                    Ok(v) => v,
                    Err(ans) => return ans,
                };
                let (updated_card, public_sheet) = {
                    let mut reg = self.data_sheets();
                    let sheet = reg.get_or_load_mut(data_dir, bot_id);
                    let Some(idx) = sheet
                        .cards
                        .iter()
                        .position(|c| c.get("id").and_then(Value::as_str) == Some(*card_id))
                    else {
                        return reply_error(
                            "card_not_found",
                            format!("No card {card_id} on the sheet."),
                        );
                    };
                    let now = iso(now_ms());
                    let mut map: Map<String, Value> =
                        sheet.cards[idx].as_object().cloned().unwrap_or_default();
                    if let Some(title) = patch.title {
                        map.insert("title".into(), Value::String(title));
                    }
                    if let Some(pinned) = patch.pinned {
                        map.insert("pinned".into(), Value::Bool(pinned));
                    }
                    map.insert("updatedAt".into(), Value::String(now.clone()));
                    let updated = Value::Object(map);
                    sheet.cards[idx] = updated.clone();
                    sheet.updated_at = now;
                    if let Err(err) = sheet.persist(data_dir) {
                        return super::failed(err);
                    }
                    (updated, sheet.public_value())
                };
                self.store().broadcast(json!({
                    "kind": "data",
                    "botId": bot_id,
                    "sheet": public_sheet,
                }));
                no_store(200, &json!({ "card": updated_card }))
            }
            ("DELETE", ["cards", card_id]) if is_card_id(card_id) => {
                let public_sheet = {
                    let mut reg = self.data_sheets();
                    let sheet = reg.get_or_load_mut(data_dir, bot_id);
                    let Some(idx) = sheet
                        .cards
                        .iter()
                        .position(|c| c.get("id").and_then(Value::as_str) == Some(*card_id))
                    else {
                        return reply_error(
                            "card_not_found",
                            format!("No card {card_id} on the sheet."),
                        );
                    };
                    let has_result = sheet.cards[idx]
                        .get("result")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty());
                    if has_result {
                        return Answer::NotPorted(
                            "dropping a DuckDB result table on card delete (F29)".into(),
                        );
                    }
                    sheet.cards.remove(idx);
                    sheet.updated_at = iso(now_ms());
                    if let Err(err) = sheet.persist(data_dir) {
                        return super::failed(err);
                    }
                    sheet.public_value()
                };
                self.store().broadcast(json!({
                    "kind": "data",
                    "botId": bot_id,
                    "sheet": public_sheet,
                }));
                no_store(200, &json!({ "ok": true }))
            }
            ("GET", ["cards", card_id, "image"]) if is_card_id(card_id) => {
                let mut reg = self.data_sheets();
                let sheet = reg.get_or_load_mut(data_dir, bot_id);
                if sheet.card(card_id).is_none() {
                    return reply_error(
                        "card_not_found",
                        format!("No card {card_id} on the sheet."),
                    );
                }
                Answer::NotPorted("chart image rendering (F29)".into())
            }
            ("GET", ["tables", _table, "stats"]) => {
                Answer::NotPorted("DuckDB table stats (F29)".into())
            }
            ("GET", ["tables", _table, "histogram"]) => {
                let column = param(req.query, "column").unwrap_or_default();
                if column.is_empty() {
                    return invalid_input("column is required.");
                }
                Answer::NotPorted("DuckDB table histogram (F29)".into())
            }
            _ => invalid_input(format!("No {} {} route.", req.method, req.path)),
        }
    }
}
