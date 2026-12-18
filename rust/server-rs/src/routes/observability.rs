//! Observability, edition, server updates, announcements, decisions, admin activity, thread
//! events, bot activity, plan usage, diagnostics, fleet, browser engine install, and provider key
//! test routes (features F37, F38, F39, plus `GET /api/edition`):
//!
//! - `GET /api/edition`
//! - `GET /api/updates/check`, `GET/POST /api/updates/server`
//! - `ANY /api/announcements`
//! - `GET /api/admin-activity`, `GET /api/admin-activity.csv`
//! - `GET /api/bots/{id}/activity`
//! - `GET /api/decisions`, `GET /api/decisions.csv`
//! - `GET /api/diagnostics/bots`, `POST /api/diagnostics/launch`, `GET /api/diagnostics/performance`
//! - `ANY /api/fleet`, `/api/fleet/workspaces`, `/api/fleet/upgrade`,
//!   `/api/fleet/workspaces/{slug}`, `/api/fleet/workspaces/{slug}/{users,suspend,resume}`
//! - `GET /api/plan-usage`
//! - `GET /api/threads/{id}/events`
//! - `POST /api/browser-engine/install`
//! - `POST /api/keys/test`
//!
//! Not ported (`501`, before mutating state):
//! - Live server self-update trigger (`POST /api/updates/server` when a Docker host runner is in
//!   `button` mode and ready to update).
//! - Live browser binary/Chrome download and install (`POST /api/browser-engine/install` after
//!   content-type `415` and uninstallable `409` checks).
//! - Live external provider / treg API key probe (`POST /api/keys/test` after provider/key/URL
//!   validation and non-TLS non-loopback refusal).
//! - Live provider OAuth plan-usage fetch (`GET /api/plan-usage` when a live non-expired provider
//!   credential exists on disk).
//! - Performance diagnostics text report (`GET /api/diagnostics/performance`) and desktop launch
//!   timing recording (`POST /api/diagnostics/launch` under `OMB_DESKTOP_PARENT=1`).
//!
//! Offline without outbound network calls:
//! - `GET /api/updates/check` returns the local `UpdateCheck` base shape (`available: false`,
//!   install kind, and update command) without contacting GitHub.
//! - `GET /api/announcements` serves `{ cards: [], disabled: true }` when disabled, or the bundled
//!   and disk-cached announcements/releases feeds without contacting GitHub.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::js::{get_str, iso, now_ms, slice_utf16, stringify_raw, trim, utf16_len};
use crate::observability::{
    PROVIDER_KEY_KINDS, activity_csv, activity_entries, announcements_response,
    bot_footprint_report, browser_engine_uninstallable_reason, decision_retention_days,
    decisions_csv, edition_for_members, edition_status, install_kind, offline_plan_usage,
    offline_update_check, parse_activity_what, parse_positive_js_int, provider_key_url_allowed,
    read_admin_activity_range, read_bot_activity, read_decision_range, read_decisions,
    read_thread_events, server_update_status,
};
use crate::turn::App;
use crate::usage_ledger::{day_stamp, parse_usage_range};
use crate::visibility::VisibleSet;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, NO_SUCH_BOT, json_answer, param, read_body_limited, refuse};

/// `readBody(req, 8192)` of `POST /api/keys/test` (`server/routes/status.ts:148`).
pub(super) const KEYS_TEST_BODY_LIMIT_BYTES: usize = 8_192;
/// `LAUNCH_BODY_MAX = 16 * 1024` of `POST /api/diagnostics/launch`
/// (`server/routes/perf-diagnostics.ts:13`).
pub(super) const LAUNCH_DIAGNOSTICS_BODY_LIMIT_BYTES: usize = 16 * 1024;

const FLEET_ENTERPRISE_REFUSAL: &str =
    "Workspaces need an enterprise licence with the admin feature.";
const UPDATES_SERVER_ADMIN_ONLY: &str = "Only an admin of this server, signed in, can update it.";

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/edition",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("edition")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_edition(&req)),
    },
    RouteSpec {
        label: "GET /api/updates/check",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("updates"), Seg::Lit("check")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.get_updates_check()),
    },
    RouteSpec {
        label: "GET /api/updates/server",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("updates"), Seg::Lit("server")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_updates_server(&req)),
    },
    RouteSpec {
        label: "POST /api/updates/server",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("updates"), Seg::Lit("server")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.post_updates_server(&req)),
    },
    RouteSpec {
        label: "ANY /api/announcements",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("announcements")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_announcements(&req)),
    },
    RouteSpec {
        label: "GET /api/admin-activity",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("admin-activity")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_admin_activity(&req, false)),
    },
    RouteSpec {
        label: "GET /api/admin-activity.csv",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("admin-activity.csv")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_admin_activity(&req, true)),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/activity",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("activity")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.get_bot_activity(&req, params[0])),
    },
    RouteSpec {
        label: "GET /api/decisions",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("decisions")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_decisions(&req)),
    },
    RouteSpec {
        label: "GET /api/decisions.csv",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("decisions.csv")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_decisions_csv(&req)),
    },
    RouteSpec {
        label: "GET /api/diagnostics/bots",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("diagnostics"), Seg::Lit("bots")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.get_diagnostics_bots()),
    },
    RouteSpec {
        label: "POST /api/diagnostics/launch",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("diagnostics"), Seg::Lit("launch")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.post_diagnostics_launch()),
    },
    RouteSpec {
        label: "GET /api/diagnostics/performance",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("diagnostics"), Seg::Lit("performance")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| {
            Answer::NotPorted(
                "performance diagnostics text report (perf/perf-report.ts not ported)".to_owned(),
            )
        }),
    },
    RouteSpec {
        label: "ANY /api/fleet",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("fleet")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| refuse(403, FLEET_ENTERPRISE_REFUSAL)),
    },
    RouteSpec {
        label: "ANY /api/fleet/workspaces",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("fleet"), Seg::Lit("workspaces")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| refuse(403, FLEET_ENTERPRISE_REFUSAL)),
    },
    RouteSpec {
        label: "ANY /api/fleet/upgrade",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("fleet"), Seg::Lit("upgrade")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| refuse(403, FLEET_ENTERPRISE_REFUSAL)),
    },
    RouteSpec {
        label: "ANY /api/fleet/workspaces/{slug}",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("fleet"), Seg::Lit("workspaces"), Seg::Slug]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| refuse(403, FLEET_ENTERPRISE_REFUSAL)),
    },
    RouteSpec {
        label: "ANY /api/fleet/workspaces/{slug}/users",
        method: None,
        pattern: RoutePattern::Exact(&[
            Seg::Lit("fleet"),
            Seg::Lit("workspaces"),
            Seg::Slug,
            Seg::Lit("users"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| refuse(403, FLEET_ENTERPRISE_REFUSAL)),
    },
    RouteSpec {
        label: "ANY /api/fleet/workspaces/{slug}/suspend",
        method: None,
        pattern: RoutePattern::Exact(&[
            Seg::Lit("fleet"),
            Seg::Lit("workspaces"),
            Seg::Slug,
            Seg::Lit("suspend"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| refuse(403, FLEET_ENTERPRISE_REFUSAL)),
    },
    RouteSpec {
        label: "ANY /api/fleet/workspaces/{slug}/resume",
        method: None,
        pattern: RoutePattern::Exact(&[
            Seg::Lit("fleet"),
            Seg::Lit("workspaces"),
            Seg::Slug,
            Seg::Lit("resume"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| refuse(403, FLEET_ENTERPRISE_REFUSAL)),
    },
    RouteSpec {
        label: "GET /api/plan-usage",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("plan-usage")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.get_plan_usage()),
    },
    RouteSpec {
        label: "GET /api/threads/{id}/events",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("threads"), Seg::Id, Seg::Lit("events")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.get_thread_events(&req, params[0])),
    },
    RouteSpec {
        label: "POST /api/browser-engine/install",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("browser-engine"), Seg::Lit("install")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.post_browser_engine_install(&req)),
    },
    RouteSpec {
        label: "POST /api/keys/test",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("keys"), Seg::Lit("test")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.post_keys_test(&req)),
    },
];

fn no_store(status: u16, body: &Value) -> Answer {
    Answer::Bytes {
        status,
        headers: vec![
            ("cache-control".to_owned(), "no-store".to_owned()),
            ("content-type".to_owned(), "application/json".to_owned()),
        ],
        body: stringify_raw(body).into_bytes(),
    }
}

fn csv_response(filename: &str, csv: String) -> Answer {
    Answer::Bytes {
        status: 200,
        headers: vec![
            (
                "content-type".to_owned(),
                "text/csv; charset=utf-8".to_owned(),
            ),
            (
                "content-disposition".to_owned(),
                format!("attachment; filename=\"{filename}\""),
            ),
            ("cache-control".to_owned(), "no-store".to_owned()),
        ],
        body: csv.into_bytes(),
    }
}

impl App {
    pub(super) fn get_edition(&self, req: &Incoming<'_>) -> Answer {
        let env = self.app_config().env().clone();
        let status = edition_status(&env, &self.engines);
        let body = if req.is_admin {
            status
        } else {
            edition_for_members(&status)
        };
        json_answer(200, body)
    }

    pub(super) fn get_updates_check(&self) -> Answer {
        let env = self.app_config().env().clone();
        let install = install_kind(self.desktop_managed, false, &env, &self.engines);
        json_answer(200, offline_update_check(install, &env))
    }

    pub(super) fn get_updates_server(&self, req: &Incoming<'_>) -> Answer {
        if !(req.is_paired_session && req.is_admin) {
            return json_answer(
                403,
                json!({ "error": UPDATES_SERVER_ADMIN_ONLY, "code": "admin_only" }),
            );
        }
        let env = self.app_config().env().clone();
        let install = install_kind(self.desktop_managed, false, &env, &self.engines);
        let (status, _, _) = server_update_status(
            install,
            &env,
            self.data_dir(),
            self.active_turns_count(),
            now_ms(),
        );
        json_answer(200, status)
    }

    pub(super) fn post_updates_server(&self, req: &Incoming<'_>) -> Answer {
        if !(req.is_paired_session && req.is_admin) {
            return json_answer(
                403,
                json!({ "error": UPDATES_SERVER_ADMIN_ONLY, "code": "admin_only" }),
            );
        }
        let env = self.app_config().env().clone();
        let install = install_kind(self.desktop_managed, false, &env, &self.engines);
        let (current, mode, has_dir) = server_update_status(
            install,
            &env,
            self.data_dir(),
            self.active_turns_count(),
            now_ms(),
        );
        if mode != "button" || !has_dir {
            return json_answer(
                409,
                json!({
                    "error": "This server can't be updated from the app.",
                    "code": "unavailable",
                    "status": current,
                }),
            );
        }
        if matches!(
            current
                .get("run")
                .and_then(|r| r.get("outcome"))
                .and_then(Value::as_str),
            Some("requested" | "running")
        ) {
            return json_answer(
                409,
                json!({
                    "error": "This server is already updating.",
                    "code": "running",
                    "status": current,
                }),
            );
        }
        if current.get("available").and_then(Value::as_bool) != Some(true) {
            return json_answer(
                409,
                json!({
                    "error": "This server is up to date.",
                    "code": "up-to-date",
                    "status": current,
                }),
            );
        }
        if current.get("retryAt").is_some() {
            return json_answer(
                429,
                json!({
                    "error": "Wait a few minutes before you ask again.",
                    "code": "too-soon",
                    "status": current,
                }),
            );
        }
        Answer::NotPorted(
            "triggering a live server self-update via the host runner (not ported)".to_owned(),
        )
    }

    pub(super) fn handle_announcements(&self, req: &Incoming<'_>) -> Answer {
        if req.method != "GET" {
            return refuse(405, "Use GET.");
        }
        json_answer(
            200,
            announcements_response(self.data_dir(), self.announcements_disabled, now_ms()),
        )
    }

    pub(super) fn get_admin_activity(&self, req: &Incoming<'_>, as_csv: bool) -> Answer {
        let now = now_ms();
        let from_param = param(req.query, "from")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| day_stamp(now - 29 * 86_400_000));
        let Some(range) =
            parse_usage_range(Some(&from_param), param(req.query, "to").as_deref(), now)
        else {
            return refuse(
                400,
                "from and to must be dates (YYYY-MM-DD), from no later than to, at most a year apart",
            );
        };
        let Some(what) = parse_activity_what(param(req.query, "what").as_deref()) else {
            return refuse(
                400,
                "what must be all, approvals, decisions, config, people, session, webhook, mcp, engine, bot, budget or visibility",
            );
        };
        let who_raw = param(req.query, "who").unwrap_or_default();
        let who = slice_utf16(&who_raw, 0, 200);
        let decisions = read_decision_range(self.data_dir(), range);
        let actions = read_admin_activity_range(self.data_dir(), range);
        let entries = activity_entries(&decisions, &actions, what, &who);
        if as_csv {
            let filename = format!(
                "activity-{}-{}.csv",
                day_stamp(range.from),
                day_stamp(range.to)
            );
            return csv_response(&filename, activity_csv(&entries));
        }
        let limit = param(req.query, "limit")
            .as_deref()
            .and_then(parse_positive_js_int)
            .map(|n| n.min(5_000))
            .unwrap_or(500);
        let (cfg, env) = {
            let cfg_state = self.app_config();
            let voice = self.voice();
            (
                cfg_state.load_effective_config(&voice),
                cfg_state.env().clone(),
            )
        };
        let retention_days = decision_retention_days(&cfg, &env);
        let total = entries.len();
        let shown: Vec<Value> = entries.into_iter().take(limit).collect();
        no_store(
            200,
            &json!({
                "entries": shown,
                "total": total,
                "from": iso(range.from),
                "to": iso(range.to),
                "retentionDays": retention_days,
                "recording": self.admin_activity_recording(),
            }),
        )
    }

    pub(super) fn get_bot_activity(&self, req: &Incoming<'_>, bot_id: &str) -> Answer {
        let thread_ids: Vec<String> = {
            let store = self.store();
            let Some(bot) = store.bot(bot_id) else {
                return refuse(404, NO_SUCH_BOT);
            };
            let visible = VisibleSet::new(&store.bots, req.viewer.clone());
            let mut seen = HashSet::new();
            let mut ids = Vec::new();
            if let Some(tid) = get_str(bot, "threadId")
                && seen.insert(tid.to_owned())
                && visible.thread(tid, &store.bots)
            {
                ids.push(tid.to_owned());
            }
            if let Some(tasks) = bot.get("tasks").and_then(Value::as_array) {
                for task in tasks {
                    if let Some(tid) = task.get("threadId").and_then(Value::as_str)
                        && seen.insert(tid.to_owned())
                        && visible.thread(tid, &store.bots)
                    {
                        ids.push(tid.to_owned());
                    }
                }
            }
            ids
        };
        let limit = match param(req.query, "limit") {
            None => 300,
            Some(raw) => match parse_positive_js_int(&raw) {
                Some(n) => n,
                None => return refuse(400, "limit must be a positive whole number"),
            },
        };
        let rows = read_bot_activity(
            self.data_dir(),
            &self.data_dir().join("events"),
            bot_id,
            &thread_ids,
            limit,
        );
        json_answer(200, json!({ "rows": rows }))
    }

    pub(super) fn get_decisions(&self, req: &Incoming<'_>) -> Answer {
        let limit = match param(req.query, "limit") {
            None => 200,
            Some(raw) => match parse_positive_js_int(&raw) {
                Some(n) => n,
                None => return refuse(400, "limit must be a positive whole number"),
            },
        };
        json_answer(
            200,
            json!({ "decisions": read_decisions(self.data_dir(), limit) }),
        )
    }

    pub(super) fn get_decisions_csv(&self, req: &Incoming<'_>) -> Answer {
        let now = now_ms();
        let Some(range) = parse_usage_range(
            param(req.query, "from").as_deref(),
            param(req.query, "to").as_deref(),
            now,
        ) else {
            return refuse(
                400,
                "from and to must be YYYY-MM-DD, from no later than to, at most a year apart",
            );
        };
        let filename = format!(
            "decisions-{}-{}.csv",
            day_stamp(range.from),
            day_stamp(range.to)
        );
        csv_response(
            &filename,
            decisions_csv(&read_decision_range(self.data_dir(), range)),
        )
    }

    pub(super) fn get_diagnostics_bots(&self) -> Answer {
        no_store(200, &bot_footprint_report(self.started_at_ms))
    }

    pub(super) fn post_diagnostics_launch(&self) -> Answer {
        if self.desktop_managed {
            return Answer::NotPorted(
                "desktop launch timing recorder (perf/launch-timings.ts not ported)".to_owned(),
            );
        }
        no_store(404, &json!({ "ok": false, "complete": false }))
    }

    pub(super) fn get_plan_usage(&self) -> Answer {
        let (cfg, env) = {
            let cfg_state = self.app_config();
            let voice = self.voice();
            (
                cfg_state.load_effective_config(&voice),
                cfg_state.env().clone(),
            )
        };
        match offline_plan_usage(&cfg, &env, now_ms()) {
            Ok(report) => no_store(200, &report),
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    pub(super) fn get_thread_events(&self, req: &Incoming<'_>, thread_id: &str) -> Answer {
        let known = {
            let store = self.store();
            store.bot_by_thread(thread_id).is_some()
        };
        if !known {
            return refuse(404, "no such thread");
        }
        let limit = match param(req.query, "limit") {
            None => None,
            Some(raw) => match parse_positive_js_int(&raw) {
                Some(n) => Some(n),
                None => return refuse(400, "limit must be a positive whole number"),
            },
        };
        json_answer(
            200,
            read_thread_events(
                &self.data_dir().join("events"),
                &self.data_dir().join("native"),
                thread_id,
                limit,
            ),
        )
    }

    pub(super) fn post_browser_engine_install(&self, req: &Incoming<'_>) -> Answer {
        let media_type = trim(
            req.content_type
                .as_deref()
                .unwrap_or("")
                .split(';')
                .next()
                .unwrap_or(""),
        )
        .to_ascii_lowercase();
        if media_type != "application/json" {
            return refuse(415, "content-type must be application/json");
        }
        let env = self.app_config().env().clone();
        if let Some(reason) = browser_engine_uninstallable_reason(&env) {
            return refuse(409, &reason);
        }
        Answer::NotPorted(
            "installing agent-browser / Chrome binary (live download and installer not ported)"
                .to_owned(),
        )
    }

    pub(super) fn post_keys_test(&self, req: &Incoming<'_>) -> Answer {
        let body = match read_body_limited(req.body_slice(), KEYS_TEST_BODY_LIMIT_BYTES) {
            Ok(b) => b,
            Err(answer) => return answer,
        };
        let obj = body.as_object();
        let provider = obj.and_then(|o| o.get("provider")).and_then(Value::as_str);
        let cfg = {
            let cfg_state = self.app_config();
            let voice = self.voice();
            cfg_state.load_effective_config(&voice)
        };
        if provider == Some("treg") {
            if let Some(raw_key) = obj.and_then(|o| o.get("key"))
                && !raw_key.is_string()
            {
                return refuse(400, "key must be a string");
            }
            let key = obj
                .and_then(|o| o.get("key"))
                .and_then(Value::as_str)
                .map(trim)
                .unwrap_or_else(|| {
                    cfg.get("treg")
                        .and_then(Value::as_object)
                        .and_then(|t| get_str(t, "key"))
                        .map(trim)
                        .unwrap_or("")
                });
            if key.is_empty() {
                return refuse(400, "No key to test. Paste one or save one first.");
            }
            if utf16_len(key) > 512 {
                return refuse(400, "That does not look like a treg key.");
            }
            return Answer::NotPorted(
                "testing live treg API key (outbound network check not ported)".to_owned(),
            );
        }
        let Some(kind) = provider.filter(|p| PROVIDER_KEY_KINDS.contains(p)) else {
            return refuse(
                400,
                &format!("provider must be one of {}", PROVIDER_KEY_KINDS.join(", ")),
            );
        };
        if let Some(raw_key) = obj.and_then(|o| o.get("key"))
            && !raw_key.is_string()
        {
            return refuse(400, "key must be a string");
        }
        let saved = cfg.get(kind).and_then(Value::as_object);
        let key = obj
            .and_then(|o| o.get("key"))
            .and_then(Value::as_str)
            .map(trim)
            .unwrap_or_else(|| {
                saved
                    .and_then(|s| get_str(s, "key"))
                    .map(trim)
                    .unwrap_or("")
            });
        if key.is_empty() {
            return refuse(400, "No key to test. Paste one or save one first.");
        }
        if utf16_len(key) > 512 {
            return refuse(400, "That does not look like an API key.");
        }
        let url_override = obj
            .and_then(|o| o.get("url"))
            .and_then(Value::as_str)
            .map(trim)
            .filter(|s| !s.is_empty())
            .or_else(|| saved.and_then(|s| get_str(s, "url")));
        if !provider_key_url_allowed(kind, url_override) {
            return no_store(200, &json!({ "ok": false, "reason": "unexpected" }));
        }
        Answer::NotPorted(
            "testing live provider API key against external endpoint (outbound network check not ported)"
                .to_owned(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use serde_json::{Value, json};

    use crate::config::Settings;
    use crate::routes::{Answer, Incoming};
    use crate::turn::App;
    use crate::visibility::Viewer;

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "orb-f39-{name}-{}-{}",
            std::process::id(),
            crate::js::new_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_app(dir: &Path, extra_env: &[(&str, &str)], config_json: Option<Value>) -> Arc<App> {
        if let Some(cfg) = config_json {
            fs::write(dir.join("config.json"), cfg.to_string()).unwrap();
        }
        let mut env = HashMap::new();
        env.insert("HOME".to_owned(), dir.to_string_lossy().into_owned());
        env.insert("OMB_TEST_SEALED_PATH".to_owned(), "1".to_owned());
        env.insert("TZ".to_owned(), "UTC".to_owned());
        for (k, v) in extra_env {
            env.insert((*k).to_owned(), (*v).to_owned());
        }
        let settings = Settings::load(dir, &env).expect("load settings");
        App::open(settings).expect("open app")
    }

    fn req<'a>(
        method: &'a str,
        path: &'a str,
        query: &'a str,
        body: &'a [u8],
        content_type: Option<&str>,
        is_admin: bool,
        is_paired_session: bool,
    ) -> Incoming<'a> {
        Incoming {
            method,
            path,
            query,
            last_event_id: None,
            viewer: Viewer::All,
            is_admin,
            is_paired_session,
            companion: false,
            actor_key: None,
            sender: None,
            session_id: None,
            session_live: None,
            authorization: None,
            content_type: content_type.map(str::to_owned),
            content_length: None,
            range: None,
            computer_secret: None,
            if_none_match: None,
            companion_device: None,
            has_origin: false,
            is_same_origin: true,
            is_service: false,
            companion_device_header: None,
            body,
            body_too_large: false,
        }
    }

    fn parse_answer(answer: Answer) -> (u16, Vec<(String, String)>, Value) {
        match answer {
            Answer::Json(status, text) => (
                status,
                vec![("content-type".to_owned(), "application/json".to_owned())],
                serde_json::from_str(&text).expect("valid json"),
            ),
            Answer::Bytes {
                status,
                headers,
                body,
            } => (
                status,
                headers,
                serde_json::from_slice(&body).expect("valid json bytes"),
            ),
            Answer::NotPorted(reason) => (501, Vec::new(), json!({ "notPorted": reason })),
            Answer::Empty(status, _) => (status, Vec::new(), Value::Null),
            Answer::Events(_) => panic!("unexpected events"),
            Answer::Pass => panic!("unexpected pass"),
        }
    }

    #[tokio::test]
    async fn edition_respects_admin_vs_member_and_enterprise_dir() {
        let dir = test_dir("edition");
        let ent = dir.join("ent");
        fs::create_dir_all(ent.join("server")).unwrap();
        fs::write(ent.join("server/index.ts"), "").unwrap();

        let app = make_app(&dir, &[("OMB_ENTERPRISE_DIR", ent.to_str().unwrap())], None);
        let (st, _, body) = parse_answer(
            app.handle(req("GET", "/api/edition", "", b"", None, true, false))
                .await,
        );
        assert_eq!(st, 200);
        assert_eq!(
            body,
            json!({
                "edition": "oss",
                "features": [],
                "notice": "enterprise layer present but OMB_LICENSE_KEY is not set"
            })
        );

        let (st_m, _, body_m) = parse_answer(
            app.handle(req("GET", "/api/edition", "", b"", None, false, true))
                .await,
        );
        assert_eq!(st_m, 200);
        assert_eq!(body_m, json!({ "edition": "oss", "features": [] }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn updates_check_and_server_guards_work_offline() {
        let dir = test_dir("updates");
        let app = make_app(&dir, &[], None);

        let (st, _, body) = parse_answer(
            app.handle(req("GET", "/api/updates/check", "", b"", None, true, false))
                .await,
        );
        assert_eq!(st, 200);
        assert_eq!(body["current"], json!("0.1.177"));
        assert_eq!(body["available"], json!(false));

        for method in ["GET", "POST"] {
            let (st, _, body) = parse_answer(
                app.handle(req(
                    method,
                    "/api/updates/server",
                    "",
                    b"{}",
                    None,
                    true,
                    false,
                ))
                .await,
            );
            assert_eq!(st, 403);
            assert_eq!(body["code"], json!("admin_only"));
        }

        // Signed-in admin session on non-docker install gets mode="command" on GET and 409 on POST.
        let (st_get, _, body_get) = parse_answer(
            app.handle(req("GET", "/api/updates/server", "", b"", None, true, true))
                .await,
        );
        assert_eq!(st_get, 200);
        assert_eq!(body_get["mode"], json!("command"));

        let (st_post, _, body_post) = parse_answer(
            app.handle(req(
                "POST",
                "/api/updates/server",
                "",
                b"{}",
                None,
                true,
                true,
            ))
            .await,
        );
        assert_eq!(st_post, 409);
        assert_eq!(body_post["code"], json!("unavailable"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn announcements_handles_disabled_enabled_and_405() {
        let dir = test_dir("ann");
        let app_disabled = make_app(&dir, &[("OMB_DISABLE_ANNOUNCEMENTS", "1")], None);
        let (st, _, body) = parse_answer(
            app_disabled
                .handle(req("GET", "/api/announcements", "", b"", None, true, false))
                .await,
        );
        assert_eq!(st, 200);
        assert_eq!(body, json!({ "cards": [], "disabled": true }));

        let (st_post, _, body_post) = parse_answer(
            app_disabled
                .handle(req(
                    "POST",
                    "/api/announcements",
                    "",
                    b"{}",
                    None,
                    true,
                    false,
                ))
                .await,
        );
        assert_eq!(st_post, 405);
        assert_eq!(body_post, json!({ "error": "Use GET." }));

        let app_enabled = make_app(&dir, &[("OMB_DISABLE_ANNOUNCEMENTS", "0")], None);
        let (st_en, _, body_en) = parse_answer(
            app_enabled
                .handle(req("GET", "/api/announcements", "", b"", None, true, false))
                .await,
        );
        assert_eq!(st_en, 200);
        assert_eq!(body_en["cards"], json!([]));
        assert!(body_en["updatedAt"].is_string());
        assert!(
            body_en["releases"]
                .as_array()
                .is_some_and(|r| !r.is_empty())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn decisions_and_admin_activity_json_and_csv_redact_and_filter() {
        let dir = test_dir("audit");
        fs::create_dir_all(dir.join("decisions")).unwrap();
        fs::create_dir_all(dir.join("admin-activity")).unwrap();
        fs::write(
            dir.join("decisions/2026-11.ndjson"),
            concat!(
                r#"{"at":"2026-11-15T10:00:00.000Z","threadId":"t1","requestId":"r1","botId":"b1","botName":"=EvilBot","tool":"Bash","summary":"run token=secretvalue123456","decision":"user-approved","source":"user","actor":{"kind":"loopback"},"via":"call"}"#,
                "\n",
                r#"{"at":"2026-11-15T10:05:00.000Z","threadId":"t1","botId":"b1","botName":"Alpha","tool":"Read","summary":"read file","decision":"auto-approved","source":"level"}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            dir.join("admin-activity/2026-11.ndjson"),
            concat!(
                r#"{"at":"2026-11-15T11:00:00.000Z","category":"config","action":"config.update","target":{"kind":"settings"},"changed":["language"],"before":{"language":"en"},"after":{"language":"fr"},"actor":{"kind":"cli"}}"#,
                "\n"
            ),
        )
        .unwrap();

        let app = make_app(&dir, &[], None);
        app.set_admin_activity_recording(Arc::new(|| true));

        // GET /api/decisions
        let (st, _, decs) = parse_answer(
            app.handle(req(
                "GET",
                "/api/decisions",
                "limit=10",
                b"",
                None,
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st, 200);
        assert_eq!(decs["decisions"].as_array().unwrap().len(), 2);

        let (st_bad, _, _) = parse_answer(
            app.handle(req(
                "GET",
                "/api/decisions",
                "limit=0",
                b"",
                None,
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_bad, 400);

        // GET /api/decisions.csv
        let Answer::Bytes {
            status,
            headers,
            body,
        } = app
            .handle(req(
                "GET",
                "/api/decisions.csv",
                "from=2026-11-01&to=2026-11-30",
                b"",
                None,
                true,
                false,
            ))
            .await
        else {
            panic!("expected csv bytes");
        };
        assert_eq!(status, 200);
        assert!(headers.iter().any(|(k, v)| {
            k == "content-disposition"
                && v == "attachment; filename=\"decisions-2026-11-01-2026-11-30.csv\""
        }));
        let csv_text = String::from_utf8(body).unwrap();
        assert!(csv_text.starts_with(
            "time,decision,source,bot,tool,summary,rule,unattended,answered_by,thread,request\n"
        ));
        // Formula-neutralized bot name & redacted secret & answered_by with voice
        assert!(csv_text.contains("'=EvilBot"));
        assert!(!csv_text.contains("secretvalue123456"));
        assert!(csv_text.contains("This computer (by voice)"));

        // GET /api/admin-activity
        let (st_act, headers_act, act) = parse_answer(
            app.handle(req(
                "GET",
                "/api/admin-activity",
                "from=2026-11-01&to=2026-11-30&what=all",
                b"",
                None,
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_act, 200);
        assert!(
            headers_act
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "no-store")
        );
        assert_eq!(act["recording"], json!(true));
        assert_eq!(act["retentionDays"], json!(180));
        // "all" includes user approval + admin action (not auto-approved "level")
        assert_eq!(act["total"], json!(2));
        assert_eq!(act["entries"][0]["type"], json!("admin"));
        assert_eq!(act["entries"][0]["who"], json!("Command line"));
        assert_eq!(act["entries"][1]["type"], json!("approval"));

        // Invalid `what` -> 400
        let (st_what, _, _) = parse_answer(
            app.handle(req(
                "GET",
                "/api/admin-activity",
                "from=2026-11-01&to=2026-11-30&what=bogus",
                b"",
                None,
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_what, 400);

        // GET /api/admin-activity.csv
        let Answer::Bytes {
            status: csv_st,
            headers: csv_hdrs,
            body: csv_body,
        } = app
            .handle(req(
                "GET",
                "/api/admin-activity.csv",
                "from=2026-11-01&to=2026-11-30",
                b"",
                None,
                true,
                false,
            ))
            .await
        else {
            panic!("expected csv bytes");
        };
        assert_eq!(csv_st, 200);
        assert!(csv_hdrs.iter().any(|(k, v)| {
            k == "content-disposition"
                && v == "attachment; filename=\"activity-2026-11-01-2026-11-30.csv\""
        }));
        let act_csv = String::from_utf8(csv_body).unwrap();
        assert!(act_csv.starts_with(
            "time,type,who,what,action,target,changed,before,after,bot,tool,summary,thread\n"
        ));
        assert!(act_csv.contains("Command line,config,config.update,settings,language"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bot_activity_and_thread_events_read_and_validate() {
        let dir = test_dir("events");
        let app = make_app(&dir, &[], None);
        let (bot_id, thread_id) = {
            let mut store = app.store();
            let bot = store
                .create_bot(
                    json!({ "name": "Inspector" }).as_object().unwrap(),
                    false,
                    None,
                )
                .expect("create bot");
            (
                bot.get("id").and_then(Value::as_str).unwrap().to_owned(),
                bot.get("threadId")
                    .and_then(Value::as_str)
                    .unwrap()
                    .to_owned(),
            )
        };
        fs::create_dir_all(dir.join("events")).unwrap();
        fs::create_dir_all(dir.join("native")).unwrap();
        fs::write(
            dir.join(format!("events/{thread_id}.ndjson")),
            format!(
                "{}\n{}\n",
                json!({
                    "eventId": "ev-1",
                    "provider": "claude",
                    "threadId": thread_id,
                    "turnId": "turn-1",
                    "itemId": "item-1",
                    "createdAt": "2026-11-15T12:00:00.000Z",
                    "type": "item.started",
                    "itemType": "tool",
                    "title": "Bash",
                    "step": { "detail": "ls -la" }
                }),
                json!({
                    "eventId": "ev-2",
                    "provider": "claude",
                    "threadId": thread_id,
                    "turnId": "turn-1",
                    "itemId": "item-1",
                    "createdAt": "2026-11-15T12:00:01.000Z",
                    "type": "item.completed",
                    "itemType": "tool",
                    "ok": true
                }),
            ),
        )
        .unwrap();
        fs::write(
            dir.join(format!("native/{thread_id}.ndjson")),
            format!(
                "{}\n",
                json!({
                    "at": "2026-11-15T12:00:00.500Z",
                    "dir": "out",
                    "source": "claude",
                    "msg": { "type": "assistant" }
                })
            ),
        )
        .unwrap();

        let (st_ev, _, evs) = parse_answer(
            app.handle(req(
                "GET",
                &format!("/api/threads/{thread_id}/events"),
                "",
                b"",
                None,
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_ev, 200);
        assert_eq!(evs["total"], json!({ "runtime": 2, "native": 1 }));
        assert_eq!(evs["entries"].as_array().unwrap().len(), 3);
        assert_eq!(evs["entries"][0]["kind"], json!("runtime"));
        assert_eq!(evs["entries"][1]["kind"], json!("native"));
        assert_eq!(evs["entries"][2]["kind"], json!("runtime"));

        let (st_act, _, act) = parse_answer(
            app.handle(req(
                "GET",
                &format!("/api/bots/{bot_id}/activity"),
                "",
                b"",
                None,
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_act, 200);
        assert_eq!(act["rows"].as_array().unwrap().len(), 1);
        assert_eq!(act["rows"][0]["tool"], json!("Bash"));
        assert_eq!(act["rows"][0]["outcome"], json!("ran"));
        assert_eq!(act["rows"][0]["label"], json!("Ran a command"));

        // 404s
        let (st_nb, _, body_nb) = parse_answer(
            app.handle(req(
                "GET",
                "/api/bots/missing-bot/activity",
                "",
                b"",
                None,
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_nb, 404);
        assert_eq!(body_nb, json!({ "error": "no such bot" }));

        let (st_nt, _, body_nt) = parse_answer(
            app.handle(req(
                "GET",
                "/api/threads/missing-thread/events",
                "",
                b"",
                None,
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_nt, 404);
        assert_eq!(body_nt, json!({ "error": "no such thread" }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fleet_diagnostics_browser_install_keys_test_and_plan_usage_boundaries() {
        let dir = test_dir("boundaries");
        let app = make_app(&dir, &[], None);

        // Fleet 403 on all methods and subpaths
        for (method, path) in [
            ("GET", "/api/fleet"),
            ("POST", "/api/fleet"),
            ("DELETE", "/api/fleet"),
            ("POST", "/api/fleet/workspaces"),
            ("DELETE", "/api/fleet/workspaces/acme"),
            ("POST", "/api/fleet/workspaces/acme/suspend"),
        ] {
            let (st, _, body) = parse_answer(
                app.handle(req(
                    method,
                    path,
                    "",
                    b"{}",
                    Some("application/json"),
                    true,
                    false,
                ))
                .await,
            );
            assert_eq!(st, 403, "{method} {path}");
            assert_eq!(
                body,
                json!({ "error": "Workspaces need an enterprise licence with the admin feature." })
            );
        }

        // Diagnostics
        let (st_db, hdrs_db, body_db) = parse_answer(
            app.handle(req(
                "GET",
                "/api/diagnostics/bots",
                "",
                b"",
                None,
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_db, 200);
        assert!(
            hdrs_db
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "no-store")
        );
        assert_eq!(body_db["bots"]["bots"], json!(0));
        assert_eq!(body_db["bots"]["cap"]["rung"], json!("none"));

        let (st_dl, hdrs_dl, body_dl) = parse_answer(
            app.handle(req(
                "POST",
                "/api/diagnostics/launch",
                "",
                b"{}",
                Some("application/json"),
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_dl, 404);
        assert!(
            hdrs_dl
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "no-store")
        );
        assert_eq!(body_dl, json!({ "ok": false, "complete": false }));

        let (st_dp, _, _) = parse_answer(
            app.handle(req(
                "GET",
                "/api/diagnostics/performance",
                "",
                b"",
                None,
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_dp, 501);

        // Browser engine install
        let (st_bi_415, _, body_bi_415) = parse_answer(
            app.handle(req(
                "POST",
                "/api/browser-engine/install",
                "",
                b"not-json",
                Some("application/octet-stream"),
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_bi_415, 415);
        assert_eq!(
            body_bi_415,
            json!({ "error": "content-type must be application/json" })
        );

        let (st_bi_501, _, _) = parse_answer(
            app.handle(req(
                "POST",
                "/api/browser-engine/install",
                "",
                b"{}",
                Some("application/json"),
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_bi_501, 501);

        // Keys test
        let (st_kt_400, _, body_kt_400) = parse_answer(
            app.handle(req(
                "POST",
                "/api/keys/test",
                "",
                b"{}",
                Some("application/json"),
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_kt_400, 400);
        assert_eq!(
            body_kt_400,
            json!({ "error": "provider must be one of anthropic, openai, openrouter, openaiCompat, xai, mistral, cerebras, groq, greenference, modelgo, meta" })
        );

        let (st_kt_nokey, _, body_kt_nokey) = parse_answer(
            app.handle(req(
                "POST",
                "/api/keys/test",
                "",
                br#"{"provider":"openai"}"#,
                Some("application/json"),
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_kt_nokey, 400);
        assert_eq!(
            body_kt_nokey,
            json!({ "error": "No key to test. Paste one or save one first." })
        );

        let (st_kt_http, hdrs_kt_http, body_kt_http) = parse_answer(
            app.handle(req(
                "POST",
                "/api/keys/test",
                "",
                br#"{"provider":"openaiCompat","key":"test-key","url":"http://example.com/v1"}"#,
                Some("application/json"),
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_kt_http, 200);
        assert!(
            hdrs_kt_http
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "no-store")
        );
        assert_eq!(body_kt_http, json!({ "ok": false, "reason": "unexpected" }));

        let (st_kt_501, _, _) = parse_answer(
            app.handle(req(
                "POST",
                "/api/keys/test",
                "",
                br#"{"provider":"openai","key":"sk-test-123"}"#,
                Some("application/json"),
                true,
                false,
            ))
            .await,
        );
        assert_eq!(st_kt_501, 501);

        // Plan usage (offline with default fleet -> missing creds)
        let (st_pu, hdrs_pu, body_pu) = parse_answer(
            app.handle(req("GET", "/api/plan-usage", "", b"", None, true, false))
                .await,
        );
        assert_eq!(st_pu, 200);
        assert!(
            hdrs_pu
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "no-store")
        );
        assert!(body_pu["fetchedAt"].is_string());
        assert!(body_pu["providers"].is_array());
        let _ = fs::remove_dir_all(&dir);
    }
}
