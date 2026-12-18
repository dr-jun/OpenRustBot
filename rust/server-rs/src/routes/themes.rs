//! Theme routes and theme-asset serving (`server/themes/routes.ts`, feature F04 / K201):
//!
//! - `GET/HEAD /api/theme-assets/{theme}/{file}`
//! - `GET /api/themes`
//! - `GET/PUT /api/themes/active`
//! - `GET/POST /api/themes/history`
//! - `POST /api/themes/import`
//! - `GET/PUT/PATCH/DELETE /api/themes/{id}`
//! - `POST /api/themes/{id}/duplicate`
//! - `GET /api/themes/{id}/export`

use serde_json::{Value, json};

use crate::js::{Obj, base36, now_ms};
use crate::memory_upkeep::json::Js;
use crate::themes::schema::{
    CSS_CHARS, THEME_BYTES, clean_name, is_skin, is_theme_id, js_from_value, parse_save_body,
    parse_theme_export,
};
use crate::themes::store::{LookWrite, Wear};
use crate::turn::App;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, failed, json_answer, read_body, read_body_limited, refuse};

/// `THEME_LIMITS.cssChars * 4 + 50_000` (`server/themes/routes.ts:107`).
pub const THEME_SAVE_BODY_LIMIT_BYTES: usize = CSS_CHARS * 4 + 50_000;

/// `Math.ceil(THEME_LIMITS.themeBytes * 1.4) + THEME_LIMITS.cssChars * 4 + 100_000`
/// (`server/themes/routes.ts:12`): `41_943_040 * 1.4 = 58_720_256`, `+ 400_000 + 100_000 = 59_220_256`.
pub const THEME_IMPORT_BODY_LIMIT_BYTES: usize =
    ((THEME_BYTES * 7) / 5) as usize + CSS_CHARS * 4 + 100_000;

const NO_PERSON_ERROR: &str = "Themes belong to a signed-in person.";
const ASSET_CSP: &str =
    "default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; sandbox";

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/theme-assets/{theme}/{file}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("theme-assets"), Seg::Slug, Seg::FileName]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "HEAD /api/theme-assets/{theme}/{file}",
        method: Some("HEAD"),
        pattern: RoutePattern::Exact(&[Seg::Lit("theme-assets"), Seg::Slug, Seg::FileName]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "GET /api/themes",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("themes")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "GET /api/themes/active",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("themes"), Seg::Lit("active")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "PUT /api/themes/active",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("themes"), Seg::Lit("active")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "GET /api/themes/history",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("themes"), Seg::Lit("history")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "POST /api/themes/history",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("themes"), Seg::Lit("history")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "POST /api/themes/import",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("themes"), Seg::Lit("import")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "GET /api/themes/{id}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("themes"), Seg::Slug]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "PUT /api/themes/{id}",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("themes"), Seg::Slug]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "PATCH /api/themes/{id}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("themes"), Seg::Slug]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "DELETE /api/themes/{id}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("themes"), Seg::Slug]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "POST /api/themes/{id}/duplicate",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("themes"), Seg::Slug, Seg::Lit("duplicate")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "GET /api/themes/{id}/export",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("themes"), Seg::Slug, Seg::Lit("export")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "ANY /api/themes",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("themes")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "ANY /api/themes/*",
        method: None,
        pattern: RoutePattern::Prefix("/api/themes/"),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
    RouteSpec {
        label: "ANY /api/theme-assets/*",
        method: None,
        pattern: RoutePattern::Prefix("/api/theme-assets/"),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_themes_route(req)),
    },
];

/// `ASSET_PATH = /^\/api\/theme-assets\/([a-z0-9][a-z0-9-]{0,47})\/([a-z0-9][a-z0-9._-]{0,99})$/`.
fn parse_asset_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/api/theme-assets/")?;
    let (theme, file) = rest.split_once('/')?;
    if file.contains('/') || !is_theme_id(theme) {
        return None;
    }
    let bytes = file.as_bytes();
    if bytes.is_empty() || bytes.len() > 100 {
        return None;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return None;
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some((theme, file))
}

/// `THEME_PATH = /^\/api\/themes\/([a-z0-9][a-z0-9-]{0,47})(\/duplicate|\/export)?$/`.
fn parse_theme_path(path: &str) -> Option<(&str, Option<&str>)> {
    let rest = path.strip_prefix("/api/themes/")?;
    match rest.split_once('/') {
        None => is_theme_id(rest).then_some((rest, None)),
        Some((id, suffix)) if is_theme_id(id) && matches!(suffix, "duplicate" | "export") => {
            Some((id, Some(suffix)))
        }
        _ => None,
    }
}

/// `activeBody`: `z.object({ id: z.string().regex(THEME_ID).nullable(), skin: z.enum([...SKIN_IDS, "system"]).optional() }).strict()`.
fn parse_active_body(value: &Value) -> Option<(Wear, Option<String>)> {
    let map = value.as_object()?;
    if map.keys().any(|k| k != "id" && k != "skin") {
        return None;
    }
    let wear = match map.get("id")? {
        Value::Null => Wear::Off,
        Value::String(id) if is_theme_id(id) => Wear::Id(id.clone()),
        _ => return None,
    };
    let skin = match map.get("skin") {
        None => None,
        Some(Value::String(skin)) if is_skin(skin) => Some(skin.clone()),
        Some(_) => return None,
    };
    Some((wear, skin))
}

/// `historyBody`: `z.object({ index: z.number().int().positive() }).strict()`.
fn parse_history_body(value: &Value) -> Option<usize> {
    let map = value.as_object()?;
    if map.len() != 1 || !map.contains_key("index") {
        return None;
    }
    let n = map.get("index")?.as_f64()?;
    if !n.is_finite() || n.fract() != 0.0 || n < 1.0 || n > 9_007_199_254_740_991.0 {
        return None;
    }
    usize::try_from(n as u64).ok()
}

/// `nameBody`: `z.object({ name: z.string().trim().min(1).max(60) }).strict()`.
fn parse_name_body(value: &Value) -> Option<String> {
    let map = value.as_object()?;
    if map.len() != 1 {
        return None;
    }
    let raw = map.get("name")?.as_str()?;
    clean_name(raw)
}

fn signed_base36(n: i64) -> String {
    if n < 0 {
        format!("-{}", base36(n.unsigned_abs()))
    } else {
        base36(n as u64)
    }
}

impl App {
    fn handle_themes_route(&self, request: Incoming<'_>) -> Answer {
        let method = request.method;
        let path = request.path;
        let asset = if matches!(method, "GET" | "HEAD") {
            parse_asset_path(path)
        } else {
            None
        };
        if asset.is_none() && path != "/api/themes" && !path.starts_with("/api/themes/") {
            // Invalid `/api/theme-assets/{theme}/{file}` segment matched by the route table's
            // looser front-door pattern: matches the original's fall-through `404 no route`.
            return refuse(404, &format!("no route: {method} {path}"));
        }
        // Personal server (`server/index.ts:12249`): `ownerOrAdmin(auth) ? "owner" : null`.
        if !request.is_admin {
            return refuse(403, NO_PERSON_ERROR);
        }
        let person = "owner";
        let store = self.themes();

        if let Some((theme_id, file_name)) = asset {
            let Some(file) = store.asset(person, theme_id, file_name) else {
                return refuse(404, "No such theme file.");
            };
            let etag = format!(
                "\"{}-{}\"",
                base36(file.bytes),
                signed_base36(file.mtime_ms.floor() as i64)
            );
            let mut headers = vec![
                ("Content-Type".to_owned(), file.kind.to_owned()),
                ("X-Content-Type-Options".to_owned(), "nosniff".to_owned()),
                ("Cache-Control".to_owned(), "private, no-cache".to_owned()),
                ("ETag".to_owned(), etag.clone()),
                ("Content-Security-Policy".to_owned(), ASSET_CSP.to_owned()),
                (
                    "Cross-Origin-Resource-Policy".to_owned(),
                    "same-origin".to_owned(),
                ),
            ];
            if request.if_none_match.as_deref() == Some(etag.as_str()) {
                return Answer::Bytes {
                    status: 304,
                    headers,
                    body: Vec::new(),
                };
            }
            headers.push(("Content-Length".to_owned(), file.bytes.to_string()));
            if method == "HEAD" {
                return Answer::Bytes {
                    status: 200,
                    headers,
                    body: Vec::new(),
                };
            }
            let bytes = match std::fs::read(&file.path) {
                Ok(bytes) => bytes,
                Err(error) => return failed(error.to_string()),
            };
            return Answer::Bytes {
                status: 200,
                headers,
                body: bytes,
            };
        }

        if path == "/api/themes" && method == "GET" {
            let list = store.list(person);
            let themes: Vec<Value> = list
                .themes
                .into_iter()
                .map(|t| {
                    json!({
                        "id": t.id,
                        "name": t.name,
                        "hasCss": t.has_css,
                        "assets": t.assets,
                    })
                })
                .collect();
            return json_answer(
                200,
                json!({
                    "active": list.active,
                    "themes": themes,
                }),
            );
        }

        if path == "/api/themes/active" {
            if method == "GET" {
                let id = store.active(person);
                let theme = id.as_deref().and_then(|id| store.read(person, id));
                let body = Js::Obj(vec![
                    ("id".to_owned(), id.map_or(Js::Null, Js::Str)),
                    (
                        "theme".to_owned(),
                        theme.map_or(Js::Null, |file| file.to_js()),
                    ),
                ])
                .stringify(false);
                return Answer::Json(200, body);
            }
            if method != "PUT" {
                return refuse(405, "GET or PUT");
            }
            let body = match read_body(request.body_slice()) {
                Ok(body) => body,
                Err(answer) => return answer,
            };
            let Some((wear, skin)) = parse_active_body(&body) else {
                return refuse(400, "id must be a saved theme's id or null");
            };
            let write = LookWrite {
                wear,
                skin,
                ..LookWrite::default()
            };
            return match store.change(person, &write, now_ms()) {
                Ok(Ok(done_skin)) => {
                    self.theme_changed(done_skin.as_deref());
                    json_answer(200, json!({ "ok": true }))
                }
                Ok(Err(refusal)) => refuse(404, &refusal.refusal),
                Err(error) => failed(error.to_string()),
            };
        }

        if path == "/api/themes/history" {
            let items = store.history(person);
            if method == "GET" {
                let wire: Vec<Value> = items
                    .into_iter()
                    .map(|item| {
                        let mut obj = Obj::new();
                        obj.insert("index".into(), json!(item.index));
                        obj.insert("at".into(), json!(item.at));
                        obj.insert("kind".into(), json!(item.change.kind.as_str()));
                        if let Some(name) = item.change.name {
                            obj.insert("name".into(), json!(name));
                        }
                        if let Some(count) = item.change.count {
                            obj.insert("count".into(), json!(count));
                        }
                        Value::Object(obj)
                    })
                    .collect();
                return json_answer(200, json!({ "items": wire }));
            }
            if method != "POST" {
                return refuse(405, "GET or POST");
            }
            let body = match read_body(request.body_slice()) {
                Ok(body) => body,
                Err(answer) => return answer,
            };
            let target = parse_history_body(&body)
                .and_then(|idx| items.into_iter().find(|item| item.index == idx));
            let Some(target) = target else {
                return refuse(400, "index must be one of the changes listed.");
            };
            return match store.restore(person, target.seq as f64, now_ms()) {
                Ok(Ok(done_skin)) => {
                    self.theme_changed(done_skin.as_deref());
                    json_answer(200, json!({ "ok": true }))
                }
                Ok(Err(refusal)) => refuse(409, &refusal.refusal),
                Err(error) => failed(error.to_string()),
            };
        }

        if path == "/api/themes/import" && method == "POST" {
            let body = match read_body_limited(request.body_slice(), THEME_IMPORT_BODY_LIMIT_BYTES)
            {
                Ok(body) => body,
                Err(answer) => return answer,
            };
            let Some(parsed) = parse_theme_export(&js_from_value(&body)) else {
                return refuse(400, "This is not a MausBot theme file.");
            };
            return match store.import_theme(person, &parsed, now_ms()) {
                Ok(Ok(id)) => json_answer(200, json!({ "id": id })),
                Ok(Err(refusal)) => refuse(400, &refusal.refusal),
                Err(error) => failed(error.to_string()),
            };
        }

        let Some((id, suffix)) = parse_theme_path(path) else {
            return refuse(404, "No such theme route.");
        };

        if suffix == Some("export") && method == "GET" {
            return match store.export_theme(person, id) {
                Ok(Some(data)) => Answer::Json(200, data.json()),
                Ok(None) => refuse(404, "No such theme."),
                Err(error) => failed(error.to_string()),
            };
        }

        if suffix == Some("duplicate") && method == "POST" {
            let body = match read_body(request.body_slice()) {
                Ok(body) => body,
                Err(answer) => return answer,
            };
            let Some(name) = parse_name_body(&body) else {
                return refuse(400, "name is required");
            };
            return match store.duplicate(person, id, &name) {
                Ok(Ok(copy_id)) => json_answer(200, json!({ "id": copy_id })),
                Ok(Err(refusal)) => refuse(400, &refusal.refusal),
                Err(error) => failed(error.to_string()),
            };
        }

        if suffix.is_some() {
            return refuse(405, "Method not allowed.");
        }

        match method {
            "GET" => match store.read(person, id) {
                Some(theme) => {
                    let body = Js::Obj(vec![
                        ("id".to_owned(), Js::Str(id.to_owned())),
                        ("theme".to_owned(), theme.to_js()),
                    ])
                    .stringify(false);
                    Answer::Json(200, body)
                }
                None => refuse(404, "No such theme."),
            },
            "PUT" => {
                let body =
                    match read_body_limited(request.body_slice(), THEME_SAVE_BODY_LIMIT_BYTES) {
                        Ok(body) => body,
                        Err(answer) => return answer,
                    };
                let file = match parse_save_body(&js_from_value(&body)) {
                    Ok(file) => file,
                    Err(issues) => {
                        let msg = issues
                            .into_iter()
                            .map(|issue| format!("{}: {}", issue.path.join("."), issue.message))
                            .collect::<Vec<_>>()
                            .join("; ");
                        return refuse(400, &msg);
                    }
                };
                let write = LookWrite {
                    saves: vec![(id.to_owned(), file)],
                    ..LookWrite::default()
                };
                match store.change(person, &write, now_ms()) {
                    Ok(Ok(_)) => {
                        if store.active(person).as_deref() == Some(id) {
                            self.theme_changed(None);
                        }
                        json_answer(200, json!({ "ok": true }))
                    }
                    Ok(Err(refusal)) => refuse(400, &refusal.refusal),
                    Err(error) => failed(error.to_string()),
                }
            }
            "PATCH" => {
                let body = match read_body(request.body_slice()) {
                    Ok(body) => body,
                    Err(answer) => return answer,
                };
                let parsed_name = parse_name_body(&body);
                let existing = store.read(person, id);
                let Some(name) = parsed_name else {
                    return refuse(400, "name is required");
                };
                let Some(mut theme) = existing else {
                    return refuse(404, "No such theme.");
                };
                theme.name = name;
                match store.save(person, id, &theme) {
                    Ok(Ok(())) => json_answer(200, json!({ "ok": true })),
                    Ok(Err(refusal)) => refuse(400, &refusal.refusal),
                    Err(error) => failed(error.to_string()),
                }
            }
            "DELETE" => {
                let was_active = store.active(person).as_deref() == Some(id);
                if let Err(error) = store.remove(person, id, now_ms()) {
                    return failed(error.to_string());
                }
                if was_active {
                    self.theme_changed(None);
                }
                json_answer(200, json!({ "ok": true }))
            }
            _ => refuse(405, "Method not allowed."),
        }
    }
}
