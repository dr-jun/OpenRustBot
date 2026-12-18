//! Browser viewers, signed-in browser sites, browser step evidence, and saved-steps routes
//! (`server/routes/browser-viewers.ts`, `server/routes/browser-sites.ts`,
//! `server/routes/browser-evidence.ts`, `server/routes/saved-steps.ts`, F20):
//! - `GET /api/bots/{id}/browser/live`
//! - `POST /api/bots/{id}/browser/action`
//! - `GET /api/bots/{id}/browser/stream`, `GET /api/bots/{id}/browser/desktop`
//! - `POST /api/bots/{id}/browser/hold`
//! - `POST /api/bots/{id}/browser/upload`
//! - `GET /api/bots/{id}/browser/download/{id}`
//! - `GET /api/browser-sites`, `POST /api/browser-sites/sign-out`
//! - `GET /api/threads/{id}/evidence`
//! - `GET /api/threads/{id}/evidence.tar`
//! - `GET /api/threads/{id}/evidence/{gen}/{file}`
//! - `DELETE /api/bots/{id}/saved-steps/{recipeId}`
//!
//! Not ported (`Answer::NotPorted`, never approximated):
//! - Live agent-browser / Chrome live viewer SSE stream, actions, hold, upload, and download
//!   once a bot has its browser enabled.
//! - Live signed-in sites enumeration and sign-out via agent-browser / Chrome.
//! - Tar streaming of browser evidence when a thread exists and carries evidence files (empty
//!   evidence tar for an existing thread is emitted directly as valid POSIX ustar).

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::js::stringify_raw;
use crate::store::write_atomic_mode;
use crate::turn::App;
use crate::visibility::VisibleSet;
use crate::zod;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, NO_SUCH_BOT, json_answer, param, read_body_limited, refuse};

const ACTION_BODY_LIMIT: usize = 32_768;
const HOLD_BODY_LIMIT: usize = 1_024;
const SITES_BODY_LIMIT: usize = 4_096;
const ANY: Seg = Seg::Any(4096);

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/bots/{id}/browser/live",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("browser"),
            Seg::Lit("live"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_browser_viewer(&req, params[0], "live", None)
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/browser/action",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("browser"),
            Seg::Lit("action"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_browser_viewer(&req, params[0], "action", None)
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/browser/hold",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("browser"),
            Seg::Lit("hold"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_browser_viewer(&req, params[0], "hold", None)
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/browser/upload",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("browser"),
            Seg::Lit("upload"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_browser_viewer(&req, params[0], "upload", None)
        }),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/browser/download/{dl}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("browser"),
            Seg::Lit("download"),
            Seg::Id,
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_browser_viewer(&req, params[0], "download", Some(params[1]))
        }),
    },
    RouteSpec {
        label: "ANY /api/bots/{id}/browser/{sub}",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("browser"), ANY]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            if matches!(
                params[1],
                "live" | "action" | "stream" | "desktop" | "hold" | "upload"
            ) {
                app.handle_browser_viewer(&req, params[0], params[1], None)
            } else {
                refuse(404, &format!("no route: {} {}", req.method, req.path))
            }
        }),
    },
    RouteSpec {
        label: "ANY /api/bots/{id}/browser/download/{dl}",
        method: None,
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("browser"),
            Seg::Lit("download"),
            Seg::Id,
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.handle_browser_viewer(&req, params[0], "download", Some(params[1]))
        }),
    },
    RouteSpec {
        label: "GET /api/browser-sites",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("browser-sites")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.get_browser_sites(&req)),
    },
    RouteSpec {
        label: "POST /api/browser-sites/sign-out",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("browser-sites"), Seg::Lit("sign-out")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_browser_sites_sign_out(&req)),
    },
    RouteSpec {
        label: "GET /api/threads/{id}/evidence",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("threads"), Seg::Id, Seg::Lit("evidence")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.get_thread_evidence(&req, params[0])),
    },
    RouteSpec {
        label: "GET /api/threads/{id}/evidence.tar",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("threads"), Seg::Id, Seg::Lit("evidence.tar")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, params| app.get_thread_evidence_tar(params[0])),
    },
    RouteSpec {
        label: "GET /api/threads/{id}/evidence/{gen}/{file}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("threads"),
            Seg::Id,
            Seg::Lit("evidence"),
            ANY,
            ANY,
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.get_thread_evidence_image(&req, params[0], params[1], params[2])
        }),
    },
    RouteSpec {
        label: "DELETE /api/bots/{id}/saved-steps/{recipe}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("saved-steps"), ANY]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, params| {
            app.delete_saved_step(params[0], params[1])
        }),
    },
];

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

fn is_browser_site_id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn is_browser_site_name(s: &str) -> bool {
    (1..=253).contains(&s.len())
        && s.bytes().all(|b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || matches!(b, b'.' | b':' | b'[' | b']' | b'-')
        })
}

fn is_generation_id(s: &str) -> bool {
    (8..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn is_evidence_image_name(s: &str) -> bool {
    let Some(mid) = s.strip_prefix("step-").and_then(|r| r.strip_suffix(".jpg")) else {
        return false;
    };
    (6..=12).contains(&mid.len()) && mid.bytes().all(|b| b.is_ascii_digit())
}

fn is_recipe_id(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_tab_id(s: &str) -> bool {
    let Some(digits) = s.strip_prefix('t') else {
        return false;
    };
    (1..=9).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
}

fn is_chooser_id(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn parse_count_param(value: Option<&str>, min: u64, max: u64) -> Result<Option<u64>, ()> {
    let Some(raw) = value else {
        return Ok(None);
    };
    if raw.is_empty() || raw.len() > 12 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    let n = raw.parse::<u64>().map_err(|_| ())?;
    if n < min || n > max {
        return Err(());
    }
    Ok(Some(n))
}

fn evidence_image_path(
    data_dir: &Path,
    thread_id: &str,
    generation: &str,
    file: &str,
) -> Option<PathBuf> {
    if !is_generation_id(generation) || !is_evidence_image_name(file) {
        return None;
    }
    let root = data_dir.join("evidence");
    let candidate = root.join(thread_id).join(generation).join(file);
    let meta = fs::symlink_metadata(&candidate).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    let real_root = fs::canonicalize(&root).ok()?;
    let real_file = fs::canonicalize(&candidate).ok()?;
    if !real_file.starts_with(&real_root) || real_file == real_root {
        return None;
    }
    Some(real_file)
}

fn read_evidence_steps(data_dir: &Path, thread_id: &str, generation: Option<&str>) -> Vec<Value> {
    let thread_dir = data_dir.join("evidence").join(thread_id);
    let gens: Vec<String> = match generation {
        Some(g) => vec![g.to_owned()],
        None => fs::read_dir(&thread_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| is_generation_id(name))
            .collect(),
    };
    let mut steps: Vec<(u64, Value)> = Vec::new();
    for gen_id in gens {
        let path = thread_dir.join(&gen_id).join("steps.jsonl");
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if obj.get("v").and_then(Value::as_u64) != Some(1) {
                continue;
            }
            let Some(step_no) = obj.get("step").and_then(Value::as_u64) else {
                continue;
            };
            steps.push((step_no, Value::Object(obj)));
        }
    }
    steps.sort_by_key(|(n, _)| *n);
    steps.into_iter().map(|(_, v)| v).collect()
}

fn build_empty_evidence_tar(steps_json: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut header = [0u8; 512];
    let name = b"steps.json";
    header[..name.len()].copy_from_slice(name);
    header[100..108].copy_from_slice(b"0000600\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    let size_oct = format!("{:011o}\0", steps_json.len());
    header[124..136].copy_from_slice(size_oct.as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    for b in &mut header[148..156] {
        *b = b' ';
    }
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    let cksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    let cksum_str = format!("{cksum:06o}\0 ");
    header[148..156].copy_from_slice(cksum_str.as_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(steps_json);
    let rem = steps_json.len() % 512;
    if rem != 0 {
        out.resize(out.len() + (512 - rem), 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

impl App {
    fn handle_browser_viewer(
        &self,
        req: &Incoming<'_>,
        bot_id: &str,
        sub: &str,
        download_id: Option<&str>,
    ) -> Answer {
        if let Some(dl) = download_id
            && dl.len() > 64
        {
            return refuse(404, &format!("no route: {} {}", req.method, req.path));
        }
        if matches!(sub, "stream" | "desktop") {
            if req.method != "GET" {
                return no_store(405, &json!({ "error": "method not allowed" }));
            }
            return no_store(426, &json!({ "error": "WebSocket upgrade required" }));
        }
        if let Some(tid) = param(req.query, "threadId") {
            let store = self.store();
            let visible = VisibleSet::new(&store.bots, req.viewer.clone());
            if !visible.everything() && !visible.thread(&tid, &store.bots) {
                return no_store(404, &json!({ "error": "no such conversation" }));
            }
        }
        let bot_browser_enabled = {
            let store = self.store();
            let Some(bot) = store.bot(bot_id) else {
                return no_store(404, &json!({ "error": NO_SUCH_BOT }));
            };
            self.built_in_browser_enabled
                && bot.get("browser").and_then(Value::as_bool) != Some(false)
        };
        if !bot_browser_enabled {
            return no_store(
                409,
                &json!({ "error": "Enable this bot's browser in its profile first." }),
            );
        }
        match (sub, req.method) {
            ("live", "GET") => Answer::NotPorted("live browser SSE viewer (F20)".into()),
            ("action", "POST") => {
                let body = match read_body_limited(req.body_slice(), ACTION_BODY_LIMIT) {
                    Ok(v) => v,
                    Err(Answer::Json(status, raw)) => {
                        return Answer::Bytes {
                            status,
                            headers: vec![
                                ("cache-control".into(), "no-store".into()),
                                ("content-type".into(), "application/json".into()),
                            ],
                            body: raw.into_bytes(),
                        };
                    }
                    Err(other) => return other,
                };
                if body.get("type").and_then(Value::as_str) == Some("client_drops") {
                    return no_store(200, &json!({ "ok": true }));
                }
                if body.get("viewerId").and_then(Value::as_str).is_none() {
                    return no_store(
                        400,
                        &json!({ "error": "A live browser connection is required." }),
                    );
                }
                Answer::NotPorted("live browser viewer action (F20)".into())
            }
            ("hold", "POST") => {
                let body = match read_body_limited(req.body_slice(), HOLD_BODY_LIMIT) {
                    Ok(v) => v,
                    Err(Answer::Json(status, raw)) => {
                        return Answer::Bytes {
                            status,
                            headers: vec![
                                ("cache-control".into(), "no-store".into()),
                                ("content-type".into(), "application/json".into()),
                            ],
                            body: raw.into_bytes(),
                        };
                    }
                    Err(other) => return other,
                };
                let held = body.get("held").and_then(Value::as_bool);
                let tab = body.get("tab").and_then(Value::as_str);
                if held.is_none() || tab.is_none_or(|t| !is_tab_id(t)) {
                    return no_store(400, &json!({ "error": "Pass held and the tab, as t1." }));
                }
                Answer::NotPorted("live browser hold (F20)".into())
            }
            ("upload", "POST") => {
                let chooser = param(req.query, "chooser").unwrap_or_default();
                if !is_chooser_id(&chooser) {
                    return no_store(400, &json!({ "error": "Name the page's file picker." }));
                }
                Answer::NotPorted("live browser file upload (F20)".into())
            }
            ("download", "GET") => Answer::NotPorted("live browser download serving (F20)".into()),
            _ => no_store(405, &json!({ "error": "method not allowed" })),
        }
    }

    fn get_browser_sites(&self, req: &Incoming<'_>) -> Answer {
        let profile = param(req.query, "profile");
        let bot = param(req.query, "bot");
        let valid = match (profile.as_deref(), bot.as_deref()) {
            (Some(p), None) if is_browser_site_id(p) => true,
            (None, Some(b)) if is_browser_site_id(b) => true,
            _ => false,
        };
        if !valid {
            return refuse(400, "Name one browser profile or one bot.");
        }
        Answer::NotPorted("reading signed-in browser sites (F20)".into())
    }

    fn post_browser_sites_sign_out(&self, req: &Incoming<'_>) -> Answer {
        let media = req
            .content_type
            .as_deref()
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if media != "application/json" {
            return refuse(415, "content-type must be application/json");
        }
        let body = match read_body_limited(req.body_slice(), SITES_BODY_LIMIT) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        let Some(obj) = body.as_object() else {
            return refuse(400, "Name one browser profile or one bot.");
        };
        let profile = obj.get("profile");
        let bot = obj.get("bot");
        let valid = match (profile, bot) {
            (Some(Value::String(p)), None) if is_browser_site_id(p) => true,
            (None, Some(Value::String(b))) if is_browser_site_id(b) => true,
            _ => false,
        };
        if !valid {
            return refuse(400, "Name one browser profile or one bot.");
        }
        if let Some(site) = obj.get("site")
            && !site.as_str().is_some_and(is_browser_site_name)
        {
            return refuse(400, "site must be a listed site");
        }
        Answer::NotPorted("signing out of browser profile sites (F20)".into())
    }

    fn get_thread_evidence(&self, req: &Incoming<'_>, thread_id: &str) -> Answer {
        if self.store().bot_by_thread(thread_id).is_none() {
            return refuse(404, "no such conversation");
        }
        let generation = param(req.query, "generation");
        let after = parse_count_param(
            param(req.query, "after").as_deref(),
            0,
            zod::MAX_SAFE_INTEGER as u64,
        );
        let limit = parse_count_param(param(req.query, "limit").as_deref(), 1, 500);
        if generation.as_deref().is_some_and(|g| !is_generation_id(g))
            || after.is_err()
            || limit.is_err()
        {
            return refuse(
                400,
                "generation, after and limit must be a turn id, a step number and 1-500",
            );
        }
        let after_val = after.unwrap_or(None).unwrap_or(0);
        let limit_val = limit.unwrap_or(None).unwrap_or(200) as usize;
        let all = read_evidence_steps(self.data_dir(), thread_id, generation.as_deref());
        let filtered: Vec<Value> = all
            .into_iter()
            .filter(|s| s.get("step").and_then(Value::as_u64).unwrap_or(0) > after_val)
            .collect();
        let has_more = filtered.len() > limit_val;
        let page: Vec<Value> = filtered
            .into_iter()
            .take(limit_val)
            .map(|mut step| {
                if let Some(obj) = step.as_object_mut() {
                    let gen_id = obj
                        .get("generation")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let img = obj.get("image").and_then(Value::as_str).map(str::to_owned);
                    if let Some(img_name) = img {
                        if evidence_image_path(self.data_dir(), thread_id, &gen_id, &img_name)
                            .is_some()
                        {
                            obj.insert(
                                "imageUrl".into(),
                                Value::String(format!(
                                    "/api/threads/{thread_id}/evidence/{gen_id}/{img_name}"
                                )),
                            );
                        } else {
                            obj.insert("imageUrl".into(), Value::Null);
                            obj.insert("imageGone".into(), Value::String("evicted".into()));
                        }
                    } else {
                        obj.insert("imageUrl".into(), Value::Null);
                    }
                }
                step
            })
            .collect();
        let next_after = if has_more {
            page.last()
                .and_then(|s| s.get("step"))
                .and_then(Value::as_u64)
        } else {
            None
        };
        no_store(
            200,
            &json!({
                "threadId": thread_id,
                "steps": page,
                "nextAfter": next_after,
            }),
        )
    }

    fn get_thread_evidence_tar(&self, thread_id: &str) -> Answer {
        if self.store().bot_by_thread(thread_id).is_none() {
            return refuse(404, "no such conversation");
        }
        let all = read_evidence_steps(self.data_dir(), thread_id, None);
        if !all.is_empty() {
            return Answer::NotPorted(
                "browser evidence tar export with step screenshots (F20)".into(),
            );
        }
        let steps_json = format!(
            "{}\n",
            serde_json::to_string_pretty(&json!({ "threadId": thread_id, "steps": [] }))
                .unwrap_or_else(|_| "{}".into())
        );
        let tar = build_empty_evidence_tar(steps_json.as_bytes());
        Answer::Bytes {
            status: 200,
            headers: vec![
                ("content-type".into(), "application/x-tar".into()),
                (
                    "content-disposition".into(),
                    format!("attachment; filename=\"browser-steps-{thread_id}.tar\""),
                ),
                ("cache-control".into(), "no-store".into()),
                ("x-content-type-options".into(), "nosniff".into()),
            ],
            body: tar,
        }
    }

    fn get_thread_evidence_image(
        &self,
        req: &Incoming<'_>,
        thread_id: &str,
        generation: &str,
        file: &str,
    ) -> Answer {
        if !is_generation_id(generation) || !is_evidence_image_name(file) {
            return refuse(404, &format!("no route: {} {}", req.method, req.path));
        }
        if self.store().bot_by_thread(thread_id).is_none() {
            return refuse(404, "no such screenshot");
        }
        let Some(path) = evidence_image_path(self.data_dir(), thread_id, generation, file) else {
            return refuse(404, "no such screenshot");
        };
        let Ok(bytes) = fs::read(&path) else {
            return refuse(404, "no such screenshot");
        };
        Answer::Bytes {
            status: 200,
            headers: vec![
                ("content-type".into(), "image/jpeg".into()),
                ("x-content-type-options".into(), "nosniff".into()),
                ("cache-control".into(), "private, no-store".into()),
            ],
            body: bytes,
        }
    }

    fn delete_saved_step(&self, bot_id: &str, recipe_id: &str) -> Answer {
        if self.store().bot(bot_id).is_none() {
            return refuse(404, "bot not found");
        }
        if !is_recipe_id(recipe_id) {
            return refuse(400, "recipe id must be letters, digits, - or _");
        }
        let path = self
            .data_dir()
            .join("bots")
            .join(bot_id)
            .join("saved-steps.json");
        let Ok(raw) = fs::read_to_string(&path) else {
            return json_answer(200, json!({ "forgotten": false }));
        };
        let Ok(Value::Object(mut doc)) = serde_json::from_str::<Value>(&raw) else {
            return json_answer(200, json!({ "forgotten": false }));
        };
        if doc.get("version").and_then(Value::as_u64) != Some(1) {
            return json_answer(200, json!({ "forgotten": false }));
        }
        let Some(recipes) = doc.get("recipes").and_then(Value::as_array) else {
            return json_answer(200, json!({ "forgotten": false }));
        };
        let before = recipes.len();
        let remaining: Vec<Value> = recipes
            .iter()
            .filter(|r| r.get("id").and_then(Value::as_str) != Some(recipe_id))
            .cloned()
            .collect();
        if remaining.len() == before {
            return json_answer(200, json!({ "forgotten": false }));
        }
        doc.insert("recipes".into(), Value::Array(remaining));
        let mut out_map = Map::new();
        out_map.insert("version".into(), json!(1));
        out_map.insert(
            "recipes".into(),
            doc.remove("recipes").unwrap_or_else(|| json!([])),
        );
        let serialized = stringify_raw(&Value::Object(out_map));
        if let Err(err) = write_atomic_mode(&path, &serialized, 0o600) {
            return super::failed(err);
        }
        json_answer(200, json!({ "forgotten": true }))
    }
}
