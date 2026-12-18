//! Thread job status view (feature F27):
//! - `GET /api/threads/{id}/job` (`server/routes/jobs.ts`, `server/job-view.ts`)
//!
//! Not ported (`501`):
//! - Long-polling (`wait > 0` when `version` matches the current job snapshot).

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::js::{get_bool, get_str, now_ms};
use crate::turn::App;
use crate::visibility::VisibleSet;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer};

const JOB_WAIT_MAX_MS: i64 = 25_000;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

pub(super) const ROUTES: &[RouteSpec] = &[RouteSpec {
    label: "GET /api/threads/{id}/job",
    method: Some("GET"),
    pattern: RoutePattern::Exact(&[Seg::Lit("threads"), Seg::Id, Seg::Lit("job")]),
    paired_allowed: true,
    handler: RouteHandler::Sync(|app, req, p| app.get_thread_job(&req, p[0])),
}];

fn err_json(status: u16, msg: &str) -> Answer {
    json_answer(status, json!({ "error": msg }))
}

fn parse_query_number(raw: Option<&str>, max: i64) -> Option<i64> {
    let Some(raw) = raw else {
        return Some(0);
    };
    if raw.is_empty() {
        return Some(0);
    }
    let value = auth_rs::js::to_number(raw);
    if !value.is_finite() || value.fract() != 0.0 || value < 0.0 || value > max as f64 {
        return None;
    }
    Some(value as i64)
}

fn base64url_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | (bytes[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    match bytes.len() - i {
        1 => {
            let n = (bytes[i] as u32) << 16;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
        }
        2 => {
            let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8);
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        }
        _ => {}
    }
    out
}

impl App {
    pub(super) fn get_thread_job(&self, req: &Incoming<'_>, thread_id: &str) -> Answer {
        let mut scope_param: Option<String> = None;
        let mut since_param: Option<String> = None;
        let mut has_since = false;
        let mut wait_param: Option<String> = None;
        let mut known = String::new();
        for (k, v) in url::form_urlencoded::parse(req.query.as_bytes()) {
            match k.as_ref() {
                "scope" if scope_param.is_none() => scope_param = Some(v.into_owned()),
                "since" => {
                    has_since = true;
                    if since_param.is_none() {
                        since_param = Some(v.into_owned());
                    }
                }
                "wait" if wait_param.is_none() => wait_param = Some(v.into_owned()),
                "version" if known.is_empty() => known = v.into_owned(),
                _ => {}
            }
        }
        let scope = scope_param.as_deref().unwrap_or("job");
        if scope != "job" && scope != "turn" {
            return err_json(400, "scope must be job or turn");
        }
        let Some(since_val) = parse_query_number(since_param.as_deref(), MAX_SAFE_INTEGER) else {
            return err_json(400, "since must be a server time in milliseconds");
        };
        let Some(wait) = parse_query_number(wait_param.as_deref(), JOB_WAIT_MAX_MS) else {
            return err_json(
                400,
                &format!("wait must be 0 to {JOB_WAIT_MAX_MS} milliseconds"),
            );
        };
        let now = now_ms();
        let since = if has_since { since_val } else { now };

        let (busy, activity) = {
            let store = self.store();
            let visible = VisibleSet::new(&store.bots, req.viewer.clone());
            if !visible.thread(thread_id, &store.bots) {
                return err_json(404, "no such conversation");
            }
            let Some(bot) = store.bot_by_thread(thread_id) else {
                return err_json(404, "no such conversation");
            };
            let bot_id = get_str(bot, "id").unwrap_or("");
            let task = store.task_by_thread(bot_id, thread_id);
            let activity = task.and_then(|t| get_str(t, "activity")).map(str::to_owned);
            let busy = task.is_some_and(|t| {
                get_bool(t, "busy")
                    || activity.as_deref() == Some("working")
                    || activity.as_deref() == Some("parked.computer")
            });
            (busy, activity)
        };
        let queued = self.queued_count(thread_id) as i64;

        let lead_name = "The bot";
        let (state, reason) = match activity.as_deref() {
            Some("waiting-on-you") => (
                "needs-input",
                format!("{lead_name} is waiting for your answer in this conversation"),
            ),
            Some("dead") => (
                "failed",
                format!("{lead_name}'s engine stopped unexpectedly"),
            ),
            Some("no-signal") => (
                "stalled",
                format!("No sign of progress from {lead_name}'s engine"),
            ),
            _ if busy || queued > 0 => (
                "running",
                if busy {
                    format!("{lead_name} is working")
                } else {
                    "A message is waiting its turn".to_owned()
                },
            ),
            _ => ("idle", "Nothing is running in this conversation".to_owned()),
        };

        let version_input = json!([
            state,
            busy,
            activity.as_deref().unwrap_or(""),
            queued,
            [],
            [],
        ])
        .to_string();
        let digest = Sha256::digest(version_input.as_bytes());
        let version = base64url_no_pad(&digest)[..16].to_owned();

        if wait > 0 && version == known {
            return Answer::NotPorted(
                "long-polling GET /api/threads/{id}/job with wait > 0 and matching version"
                    .to_owned(),
            );
        }

        let mut conversation = Map::new();
        conversation.insert("kind".into(), json!("bot"));
        conversation.insert("busy".into(), json!(busy));
        if let Some(act) = activity {
            conversation.insert("activity".into(), json!(act));
        }
        conversation.insert("queued".into(), json!(queued));

        let mut out = Map::new();
        out.insert("threadId".into(), json!(thread_id));
        out.insert("scope".into(), json!(scope));
        out.insert("since".into(), json!(since));
        out.insert("now".into(), json!(now_ms()));
        out.insert("state".into(), json!(state));
        out.insert("reason".into(), json!(reason));
        out.insert("version".into(), json!(version));
        out.insert("conversation".into(), Value::Object(conversation));
        out.insert("roots".into(), json!([]));
        out.insert("nodes".into(), json!([]));
        out.insert("hidden".into(), json!(0));
        out.insert(
            "counts".into(),
            json!({
                "queued": 0,
                "running": 0,
                "waiting": 0,
                "needsInput": 0,
                "completed": 0,
                "failed": 0,
                "cancelled": 0,
            }),
        );
        out.insert("needsInput".into(), json!([]));
        json_answer(200, Value::Object(out))
    }
}
