//! Team context and team memory routes (`server/routes/team-context.ts`, feature F16 / K206):
//!
//! - `GET /api/section-context?section=...`
//! - `PUT /api/section-context?section=...`
//! - `GET /api/team-memory?section=...`
//! - `POST /api/team-memory?section=...`
//! - `PATCH /api/team-memory/{id}?section=...`
//! - `DELETE /api/team-memory/{id}?section=...&revision=...`

use serde_json::{Value, json};

use crate::js::{Obj, get, get_str, now_ms, truthy, utf16_len};
use crate::section_context::{
    SECTION_CONTEXT_MAX_BYTES, read_section_context, section_context_key, section_context_label,
    write_section_context,
};
use crate::team_memory::{
    ResolveAnswer, TEAM_MEMORY_KINDS, TeamMemory, TeamMemoryError, TeamMemoryInput,
    TeamMemoryPatch, TeamMemoryResolution, TeamMemorySource,
};
use crate::turn::App;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, failed, json_answer, param, read_body, refuse};

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/section-context",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("section-context")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_section_context(req, false)),
    },
    RouteSpec {
        label: "PUT /api/section-context",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("section-context")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_section_context(req, true)),
    },
    RouteSpec {
        label: "GET /api/team-memory",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-memory")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_team_memory_collection(req, false)),
    },
    RouteSpec {
        label: "POST /api/team-memory",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-memory")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.handle_team_memory_collection(req, true)),
    },
    RouteSpec {
        label: "PATCH /api/team-memory/{id}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-memory"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.handle_team_memory_item(req, p[0], false)),
    },
    RouteSpec {
        label: "DELETE /api/team-memory/{id}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-memory"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.handle_team_memory_item(req, p[0], true)),
    },
];

pub(super) fn js_try_to_string(value: &Value) -> Result<String, &'static str> {
    match value {
        Value::Null => Ok("null".to_owned()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Number(n) => Ok(crate::js::stringify_raw(&Value::Number(n.clone()))),
        Value::String(s) => Ok(s.clone()),
        Value::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                if item.is_null() {
                    parts.push(String::new());
                } else {
                    parts.push(js_try_to_string(item)?);
                }
            }
            Ok(parts.join(","))
        }
        Value::Object(map) => {
            if map.contains_key("toString") {
                Err("Cannot convert object to primitive value")
            } else {
                Ok("[object Object]".to_owned())
            }
        }
    }
}

fn team_memory_error_answer(error: TeamMemoryError) -> Answer {
    let mut out = Obj::new();
    out.insert("error".into(), json!(error.message()));
    if let Some(key) = error.error_key() {
        out.insert("errorKey".into(), json!(key));
    }
    json_answer(error.status(), Value::Object(out))
}

fn updated_at_value(updated_at: Option<f64>) -> Value {
    match updated_at {
        None => Value::Null,
        Some(n)
            if n.fract() == 0.0
                && n >= i64::MIN as f64
                && n <= i64::MAX as f64
                && !(n == 0.0 && n.is_sign_negative()) =>
        {
            json!(n as i64)
        }
        Some(n) => serde_json::Number::from_f64(n)
            .map(Value::Number)
            .unwrap_or(Value::Null),
    }
}

impl App {
    fn handle_section_context(&self, request: Incoming<'_>, is_put: bool) -> Answer {
        let Some(requested) = param(request.query, "section") else {
            return refuse(400, "section is required");
        };
        let section = section_context_key(Some(&requested)).to_owned();
        if utf16_len(&section) > 60 {
            return refuse(400, "section must be at most 60 characters");
        }
        let exists = if section.is_empty() {
            true
        } else {
            let store = self.store();
            store.sections().iter().any(|s| s == &section)
                || store.bots.iter().any(|bot| {
                    !truthy(get(bot, "hidden"))
                        && section_context_key(get_str(bot, "section")) == section
                })
        };
        if !exists {
            return json_answer(
                404,
                json!({
                    "error": "no such department",
                    "errorKey": "serverError.department.missing",
                }),
            );
        }
        let label = section_context_label(Some(&section));
        if !is_put {
            let ctx = read_section_context(self.data_dir(), Some(&section));
            return json_answer(
                200,
                json!({
                    "section": section,
                    "label": label,
                    "text": ctx.as_ref().map_or("", |c| c.text.as_str()),
                    "updatedAt": updated_at_value(ctx.as_ref().map(|c| c.updated_at)),
                    "maxBytes": SECTION_CONTEXT_MAX_BYTES,
                }),
            );
        }
        let body = match read_body(request.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Some(text) = body.as_object().and_then(|m| m.get("text")?.as_str()) else {
            return refuse(400, "text must be a string");
        };
        if text.len() > SECTION_CONTEXT_MAX_BYTES {
            return refuse(
                400,
                &format!(
                    "section context is capped at {}KB",
                    SECTION_CONTEXT_MAX_BYTES / 1000
                ),
            );
        }
        match write_section_context(self.data_dir(), Some(&section), text, now_ms()) {
            Ok(ctx) => json_answer(
                200,
                json!({
                    "ok": true,
                    "section": section,
                    "label": label,
                    "text": ctx.as_ref().map_or("", |c| c.text.as_str()),
                    "updatedAt": updated_at_value(ctx.as_ref().map(|c| c.updated_at)),
                    "maxBytes": SECTION_CONTEXT_MAX_BYTES,
                }),
            ),
            Err(err) => match err.user_error_key() {
                Some(key) => json_answer(500, json!({ "error": err.message(), "errorKey": key })),
                None => failed(err.message()),
            },
        }
    }

    fn handle_team_memory_collection(&self, request: Incoming<'_>, is_post: bool) -> Answer {
        let Some(requested) = param(request.query, "section") else {
            return refuse(400, "section is required");
        };
        let section = section_context_key(Some(&requested)).to_owned();
        if !section.is_empty() && !self.store().sections().iter().any(|s| s == &section) {
            return json_answer(
                404,
                json!({
                    "error": "No such department",
                    "errorKey": "serverError.department.notFound",
                }),
            );
        }
        if utf16_len(&section) > 60 {
            return refuse(400, "section must be at most 60 characters");
        }
        if !is_post {
            let mut tm = self.team_memory();
            let entries = tm.list(Some(&section), false);
            let loaded_ids = tm.prompt_selection(Some(&section)).loaded_ids;
            return json_answer(
                200,
                json!({
                    "section": section,
                    "label": section_context_label(Some(&section)),
                    "entries": entries,
                    "loadedIds": loaded_ids,
                }),
            );
        }
        let body = match read_body(request.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Some(map) = body.as_object() else {
            return refuse(
                400,
                &format!("kind must be one of {}", TEAM_MEMORY_KINDS.join(", ")),
            );
        };
        // `server/routes/team-context.ts:29` evaluates `String(body.kind)` outside the `try`
        // block (so an unconvertible object such as `{"toString":"term"}` surfaces as 500), and
        // `TeamMemory.normalize` (`server/team-memory.ts:183`) checks `TEAM_MEMORY_KINDS.includes`
        // against the raw uncoerced `body.kind` (so non-strings like `["person"]` are 400 and
        // never written).
        let raw_kind = map.get("kind");
        let coerced_kind = match raw_kind {
            Some(v) => match js_try_to_string(v) {
                Ok(s) => s,
                Err(err) => return refuse(500, err),
            },
            None => "undefined".to_owned(),
        };
        if !TEAM_MEMORY_KINDS.contains(&coerced_kind.as_str()) {
            return refuse(
                400,
                &format!("kind must be one of {}", TEAM_MEMORY_KINDS.join(", ")),
            );
        }
        let Some(kind_str) = raw_kind.and_then(Value::as_str).map(str::to_owned) else {
            return refuse(
                400,
                &format!("kind must be one of {}", TEAM_MEMORY_KINDS.join(", ")),
            );
        };
        let name = match map.get("name").filter(|v| !v.is_null()) {
            Some(v) => match js_try_to_string(v) {
                Ok(s) => s,
                Err(err) => return refuse(400, err),
            },
            None => String::new(),
        };
        let detail = match map.get("detail").filter(|v| !v.is_null()) {
            Some(v) => match js_try_to_string(v) {
                Ok(s) => s,
                Err(err) => return refuse(400, err),
            },
            None => String::new(),
        };
        let aliases = match map.get("aliases").and_then(Value::as_array) {
            Some(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    match js_try_to_string(item) {
                        Ok(s) => out.push(s),
                        Err(err) => return refuse(400, err),
                    }
                }
                Some(out)
            }
            None => None,
        };
        let key = map.get("key").and_then(Value::as_str).map(str::to_owned);
        let raw_input = TeamMemoryInput {
            kind: kind_str,
            name,
            detail,
            aliases,
            key,
        };
        let normalized = match TeamMemory::normalize(&raw_input) {
            Ok(norm) => norm,
            Err(err) => return refuse(400, err.message()),
        };
        let mut tm = self.team_memory();
        let exists_accepted = tm.list(Some(&section), false).iter().any(|entry| {
            entry.get("status").and_then(Value::as_str) == Some("accepted")
                && entry.get("key").and_then(Value::as_str) == Some(normalized.key.as_str())
        });
        if exists_accepted {
            return refuse(
                409,
                "This fact already exists. Edit its current revision instead of adding a replacement.",
            );
        }
        let source = TeamMemorySource {
            bot_id: String::new(),
            bot_name: "you".to_owned(),
            thread_id: String::new(),
            at: now_ms(),
            message_id: None,
            turn_id: None,
            quote: None,
        };
        let (proposed, status) = match tm.propose(
            Some(&section),
            &TeamMemoryInput {
                kind: normalized.kind,
                name: normalized.name,
                detail: normalized.detail,
                aliases: Some(normalized.aliases),
                key: Some(normalized.key),
            },
            &source,
        ) {
            Ok(res) => res,
            Err(err) => return refuse(400, err.message()),
        };
        if status == "proposed"
            && let Some(id) = get_str(&proposed, "id")
            && let Err(err) = tm.resolve(Some(&section), id, ResolveAnswer::Accept, None)
        {
            return refuse(400, err.message());
        }
        let entries = tm.list(Some(&section), false);
        let loaded_ids = tm.prompt_selection(Some(&section)).loaded_ids;
        json_answer(201, json!({ "entries": entries, "loadedIds": loaded_ids }))
    }

    fn handle_team_memory_item(&self, request: Incoming<'_>, id: &str, is_delete: bool) -> Answer {
        let Some(requested) = param(request.query, "section") else {
            return refuse(400, "section is required");
        };
        let section = section_context_key(Some(&requested)).to_owned();
        let (body_obj, expected_revision) = if is_delete {
            let rev = param(request.query, "revision");
            (None, rev)
        } else {
            let body = match read_body(request.body_slice()) {
                Ok(body) => body,
                Err(answer) => return answer,
            };
            let rev = body
                .as_object()
                .and_then(|m| m.get("expectedRevision")?.as_str())
                .map(str::to_owned);
            (Some(body), rev)
        };
        let Some(expected_rev) = expected_revision.filter(|s| !s.is_empty()) else {
            return refuse(428, "Reload this memory and send its expectedRevision.");
        };

        let mut tm = self.team_memory();
        if is_delete {
            match tm.remove(Some(&section), id, Some(&expected_rev)) {
                Ok(false) => return refuse(404, "no such entry"),
                Ok(true) => {}
                Err(err) => return team_memory_error_answer(err),
            }
        } else {
            let body = body_obj.unwrap_or(Value::Null);
            let Some(map) = body.as_object() else {
                return refuse(400, "Invalid memory edit");
            };
            if map.get("accept") == Some(&Value::Bool(true)) {
                match tm.resolve(
                    Some(&section),
                    id,
                    ResolveAnswer::Accept,
                    Some(&expected_rev),
                ) {
                    Ok(TeamMemoryResolution::NotClaimed) => return refuse(404, "no such entry"),
                    Ok(TeamMemoryResolution::Claimed(_)) => {}
                    Err(err) => return team_memory_error_answer(err),
                }
            } else {
                let mut patch = TeamMemoryPatch::default();
                if let Some(v) = map.get("name") {
                    let Some(s) = v.as_str() else {
                        return refuse(400, "Invalid memory edit");
                    };
                    patch.name = Some(s.to_owned());
                }
                if let Some(v) = map.get("detail") {
                    let Some(s) = v.as_str() else {
                        return refuse(400, "Invalid memory edit");
                    };
                    patch.detail = Some(s.to_owned());
                }
                if let Some(v) = map.get("aliases") {
                    let Some(arr) = v.as_array() else {
                        return refuse(400, "Invalid memory edit");
                    };
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let Some(s) = item.as_str() else {
                            return refuse(400, "Invalid memory edit");
                        };
                        out.push(s.to_owned());
                    }
                    patch.aliases = Some(out);
                }
                if let Some(v) = map.get("kind") {
                    let Some(s) = v.as_str() else {
                        return refuse(400, "Invalid memory edit");
                    };
                    if !TEAM_MEMORY_KINDS.contains(&s) {
                        return refuse(400, "Invalid memory edit");
                    }
                    patch.kind = Some(s.to_owned());
                }
                if let Some(v) = map.get("pinned") {
                    let Some(b) = v.as_bool() else {
                        return refuse(400, "Invalid memory edit");
                    };
                    patch.pinned = Some(b);
                }
                if let Some(v) = map.get("key") {
                    let Some(s) = v.as_str() else {
                        return refuse(400, "Invalid memory edit");
                    };
                    patch.key = Some(s.to_owned());
                }
                match tm.update(Some(&section), id, &patch, Some(&expected_rev)) {
                    Ok(None) => return refuse(404, "no such entry"),
                    Ok(Some(_)) => {}
                    Err(err) => return team_memory_error_answer(err),
                }
            }
        }
        let entries = tm.list(Some(&section), false);
        let loaded_ids = tm.prompt_selection(Some(&section)).loaded_ids;
        json_answer(200, json!({ "entries": entries, "loadedIds": loaded_ids }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_try_to_string_matches_js_toprimitive_for_json_values() {
        assert_eq!(js_try_to_string(&json!(["person"])).unwrap(), "person");
        assert_eq!(js_try_to_string(&json!([["term"]])).unwrap(), "term");
        assert_eq!(
            js_try_to_string(&json!({"valueOf": 1})).unwrap(),
            "[object Object]"
        );
        assert_eq!(
            js_try_to_string(&json!({"toString": "term"})).unwrap_err(),
            "Cannot convert object to primitive value"
        );
        assert_eq!(
            js_try_to_string(&json!([{"toString": "term"}])).unwrap_err(),
            "Cannot convert object to primitive value"
        );
    }
}
