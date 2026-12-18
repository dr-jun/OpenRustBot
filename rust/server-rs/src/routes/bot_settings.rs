//! Standalone F06 bot settings, soul, history, allowlist, overview, system prompt, presets,
//! defaults, and local-computer interrupt routes (`server/routes/bot-settings.ts`,
//! `server/routes/bot-order.ts`, `server/routes/bot-presets.ts`,
//! `server/routes/bot-lifecycle.ts`, `server/index.ts:14553-14695`).

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::bot_overview::{OverviewInput, OverviewSkill, build_bot_overview};
use crate::bot_presets::{
    ORG_PRESET_REMOVE_MESSAGE, PRESET_UNAVAILABLE_MESSAGE, RemovePresetOutcome, list_bot_presets,
    remove_file_preset,
};
use crate::command_allowlist::{COMMAND_ALLOWLIST_DRIVERS, command_allowlist_candidate};
use crate::js::{Obj, clean_bot_obj, get, get_bool, get_str, obj, trim, truthy, utf16_len};
use crate::profile::{
    SOUL_MAX_BYTES, SoulDrift, parse_profile_patch, parse_profile_patch_opts, profile_revision,
    profile_snapshot, read_history, read_soul_drift, record_profile_change_as, soul_changes,
    soul_file_path, write_soul_mirror,
};
use crate::store::Store;
use crate::turn::App;
use crate::visibility::{Viewer, VisibleSet};
use crate::wire::approval_mode_for;
use crate::words;

use super::bot_messages::PINNED_CLIENT_THREAD_ERROR;
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, BodySlice, NO_SUCH_BOT, failed, is_id, json_answer, param, read_body, refuse};

/// `MAX_ALWAYS_ALLOW` (`server/always-allow.ts:9`).
pub(super) const MAX_ALWAYS_ALLOW: usize = 200;

/// `EFFORT_LEVELS` (`shared/wire.ts`).
pub(super) const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// `LIVE_VOICE_OPTIONS` + `GEMINI_LIVE_VOICE_OPTIONS` (`packages/phone-protocol/src/live-call.ts`).
const LIVE_VOICE_IDS: [&str; 39] = [
    "marin", "cedar", "alloy", "ash", "ballad", "coral", "echo", "sage", "shimmer", "verse",
    "gleam", "meridian", "quartz", "ripple", "vesper", "willow", "stone", "delta", "cinder",
    "beacon", "bossa", "tempo", "nuri", "juni", "flitz", "brise", "sillage", "nira", "harema",
    "shida", "noeul", "Puck", "Charon", "Kore", "Fenrir", "Aoede", "Leda", "Orus", "Zephyr",
];

pub(super) fn is_bot_live_voice(value: &Value) -> bool {
    value.as_str().is_some_and(|s| LIVE_VOICE_IDS.contains(&s))
}

/// `isModelVariant` (`server/contracts.ts`): non-empty string up to 64 chars matching `^[\w.:-]+$`.
pub(crate) fn is_model_variant(value: &Value) -> bool {
    value.as_str().is_some_and(|s| {
        !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    })
}

/// `normalizeOutboundPolicy` (`packages/phone-protocol/src/outbound.ts:108-112`).
pub(super) fn normalize_outbound_policy(value: &Value) -> Option<Value> {
    let policy = value.as_object()?.get("policy")?.as_str()?;
    matches!(policy, "ask" | "allow").then(|| json!({ "policy": policy }))
}

/// `withAlwaysAllowKey` (`server/always-allow.ts:12-15`).
fn with_always_allow_key(existing: Option<&Value>, key: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(items) = existing.and_then(Value::as_array) {
        for item in items.iter().filter_map(Value::as_str) {
            if seen.insert(item.to_owned()) {
                out.push(item.to_owned());
            }
        }
    }
    if seen.insert(key.to_owned()) {
        out.push(key.to_owned());
    }
    (out.len() <= MAX_ALWAYS_ALLOW).then_some(out)
}

/// `userError(key, params)` helper returning `{ error, errorKey, errorParams? }`.
pub(super) fn user_error_answer(
    status: u16,
    key: &str,
    error: String,
    params: Option<Value>,
) -> Answer {
    let mut body = Obj::new();
    body.insert("error".into(), json!(error));
    body.insert("errorKey".into(), json!(key));
    if let Some(p) = params {
        body.insert("errorParams".into(), p);
    }
    json_answer(status, Value::Object(body))
}

/// `checkedModelSelection` (`server/index.ts:2543-2608`).
///
/// Handles all structural validation, effort/variant validation, busy-thread refusal, and
/// configured `claudeAgent` engine validation. Requests that require `requireAvailableModel: true`
/// or target an unconfigured engine instance return `ModelCheckResult::NotPorted` (F15 boundary:
/// dynamic `ProviderRegistry` / fleet additions / live model catalog).
pub(super) enum ModelCheckResult {
    Ok(Obj),
    Refuse(Answer),
    NotPorted(String),
}

pub(super) fn checked_model_selection(
    app: &App,
    raw: &Value,
    current: Option<(&Obj, bool)>,
    require_available_model: bool,
) -> ModelCheckResult {
    let Some(value) = raw.as_object() else {
        return ModelCheckResult::Refuse(refuse(400, "modelSelection must be an object"));
    };
    let Some(instance_id) = value
        .get("instanceId")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
    else {
        return ModelCheckResult::Refuse(refuse(400, "modelSelection.instanceId is required"));
    };
    let Some(model) = value
        .get("model")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
    else {
        return ModelCheckResult::Refuse(refuse(400, "modelSelection.model is required"));
    };
    let mut selection = obj(json!({ "instanceId": instance_id, "model": model }));
    if let Some(effort) = value.get("effort") {
        let Some(effort_str) = effort.as_str().filter(|s| EFFORT_LEVELS.contains(s)) else {
            let shown = match effort {
                Value::String(s) => s.clone(),
                Value::Null => "null".to_owned(),
                other => other.to_string(),
            };
            return ModelCheckResult::Refuse(refuse(
                400,
                &format!("effort \"{shown}\" is not recognized"),
            ));
        };
        selection.insert("effort".into(), json!(effort_str));
    }
    if let Some(variant) = value.get("variant") {
        if !is_model_variant(variant) {
            return ModelCheckResult::Refuse(refuse(
                400,
                "variant must be a non-empty model variant ID",
            ));
        }
        if value.contains_key("effort") {
            return ModelCheckResult::Refuse(refuse(
                400,
                "choose either a model variant or an effort level",
            ));
        }
        selection.insert("variant".into(), variant.clone());
    }
    if let Some((cur_sel, busy)) = current {
        let cur_inst = get_str(cur_sel, "instanceId").unwrap_or("");
        let cur_model = get_str(cur_sel, "model").unwrap_or("");
        if busy && (instance_id != cur_inst || model != cur_model) {
            return ModelCheckResult::Refuse(user_error_answer(
                409,
                "serverError.model.botBusy",
                "the bot is working — stop it before changing models".to_owned(),
                None,
            ));
        }
    }
    // F15 boundary: `requireAvailableModel: true` checks live `ProviderRegistry` offered models,
    // and non-configured `instanceId`s may exist via `PRODUCT_FLEET_ADDITIONS` (whose capabilities
    // like `effortLevels` / `modelVariants` / `driverKind` live in F15's ProviderRegistry).
    if require_available_model {
        return ModelCheckResult::NotPorted(
            "checking model availability against the provider catalog (F15 ProviderRegistry)"
                .to_owned(),
        );
    }
    if app.engines.contains_key(instance_id) {
        // Configured `claudeAgent` instance: supports all EFFORT_LEVELS, no modelVariants.
        if selection.contains_key("variant") {
            return ModelCheckResult::Refuse(refuse(
                400,
                "model variants are not offered by this bot's engine",
            ));
        }
        return ModelCheckResult::Ok(selection);
    }
    // Unknown / fleet-addition instanceId: its capabilities & driverKind require F15.
    ModelCheckResult::NotPorted(format!(
        "selecting model instance \"{instance_id}\" (requires F15 ProviderRegistry)"
    ))
}

/// `supportsApprovalMode(selection, mode)` for configured `claudeAgent` instances.
/// Returns `None` when the target instance is outside `self.engines` (F15 boundary).
pub(super) fn supports_approval_mode_for_engine(
    app: &App,
    selection: &Obj,
    mode: &str,
) -> Option<bool> {
    let instance_id = get_str(selection, "instanceId").unwrap_or("");
    if !app.engines.contains_key(instance_id) {
        return None;
    }
    approval_mode_rs::port::supports_approval_mode(
        Some("claudeAgent".to_owned()),
        Value::String(mode.to_owned()),
    )
    .ok()
}

/// `requestedTaskBot(botId, rawThreadId)` (`server/index.ts:2217-2227`).
pub(super) fn requested_task_bot(
    store: &Store,
    bot_id: &str,
    raw_thread_id: Option<&Value>,
) -> Result<Obj, Answer> {
    let Some(profile) = store.bot(bot_id) else {
        return Err(refuse(404, NO_SUCH_BOT));
    };
    let thread_id = match raw_thread_id {
        None => get_str(profile, "threadId").unwrap_or("").to_owned(),
        Some(Value::String(id)) if is_id(id) => id.clone(),
        Some(_) => return Err(refuse(400, "threadId must be a task id")),
    };
    store
        .project_bot_for_task(bot_id, &thread_id)
        .ok_or_else(|| refuse(404, "no such task"))
}

/// `requirePinnedClientThread` (`server/routes/pinned-client-thread.ts`).
pub(super) fn check_pinned_client_thread(
    store: &Store,
    bot_id: &str,
    has_thread_id: bool,
    is_paired_session: bool,
    companion: bool,
) -> Result<(), Answer> {
    if !has_thread_id && (is_paired_session || companion) && store.tasks_len(bot_id) > 1 {
        return Err(refuse(409, PINNED_CLIENT_THREAD_ERROR));
    }
    Ok(())
}

/// `parseSkillSource` (`server/skill-fetch.ts:99-132`): returns `Err(message)` for invalid
/// sources, or `Ok(())` when the source looks like a valid GitHub / skills.sh target.
fn validate_skill_source(input: &str) -> Result<(), &'static str> {
    let text = trim(input);
    if text.is_empty() {
        return Err("paste a GitHub repository, folder, or SKILL.md URL");
    }
    let invalid =
        "that does not look like a GitHub or skills.sh repository, folder, or SKILL.md URL";
    let is_owner_or_repo = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
            && !s.bytes().all(|b| b == b'.')
    };
    let decode_component = |s: &str| -> Option<String> {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = (bytes[i + 1] as char).to_digit(16)?;
                let lo = (bytes[i + 2] as char).to_digit(16)?;
                out.push(((hi << 4) | lo) as u8);
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).ok()
    };
    let check_target =
        |owner: &str, repo: &str, ref_opt: Option<&str>, path: &str| -> Result<(), &'static str> {
            if !is_owner_or_repo(owner) || !is_owner_or_repo(repo) {
                return Err(invalid);
            }
            if let Some(r) = ref_opt {
                let decoded_ref = decode_component(r).ok_or(invalid)?;
                if decoded_ref.is_empty()
                    || decoded_ref == "."
                    || decoded_ref == ".."
                    || decoded_ref
                        .chars()
                        .any(|c| c.is_whitespace() || c == '?' || c == '#')
                {
                    return Err(invalid);
                }
            }
            for seg in path.split('/').filter(|s| !s.is_empty()) {
                let decoded = decode_component(seg).ok_or(invalid)?;
                if decoded.split('/').any(|p| p == "." || p == "..") {
                    return Err(invalid);
                }
            }
            Ok(())
        };

    let lower = text.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("https://raw.githubusercontent.com/")
        .or_else(|| lower.strip_prefix("http://raw.githubusercontent.com/"))
    {
        let is_https = lower.starts_with("https://");
        let orig_rest = &text[text.len() - rest.len()..];
        if orig_rest.to_ascii_lowercase().ends_with("/skill.md") {
            if !is_https {
                return Err(
                    "paste an https:// raw.githubusercontent.com link instead of plain http",
                );
            }
            let without_file = &orig_rest[..orig_rest.len() - "SKILL.md".len()];
            let mut parts = without_file.split('/');
            let owner = parts.next().unwrap_or("");
            let repo = parts.next().unwrap_or("");
            let tail: Vec<&str> = parts.filter(|s| !s.is_empty()).collect();
            let named = if tail.len() >= 2
                && tail[0] == "refs"
                && (tail[1] == "heads" || tail[1] == "tags")
            {
                3
            } else {
                1
            };
            if tail.len() < named {
                return Err(invalid);
            }
            return check_target(owner, repo, Some(tail[named - 1]), &tail[named..].join("/"));
        }
    }

    let stripped = text.split(['?', '#']).next().unwrap_or(text);
    let stripped_lower = stripped.to_ascii_lowercase();
    if let Some(rest_lower) = stripped_lower
        .strip_prefix("https://github.com/")
        .or_else(|| stripped_lower.strip_prefix("http://github.com/"))
    {
        let orig_rest = &stripped[stripped.len() - rest_lower.len()..];
        let segs: Vec<&str> = orig_rest.split('/').collect();
        if segs.len() >= 5
            && segs[2].eq_ignore_ascii_case("blob")
            && segs
                .last()
                .is_some_and(|s| s.eq_ignore_ascii_case("skill.md"))
        {
            let dir_path = if segs.len() > 5 {
                segs[4..segs.len() - 1].join("/")
            } else {
                String::new()
            };
            return check_target(segs[0], segs[1], Some(segs[3]), &dir_path);
        }
        let trimmed_rest = orig_rest.trim_end_matches('/');
        let tsegs: Vec<&str> = trimmed_rest.split('/').collect();
        if tsegs.len() == 2 {
            let repo = tsegs[1]
                .strip_suffix(".git")
                .or_else(|| tsegs[1].strip_suffix(".GIT"))
                .unwrap_or(tsegs[1]);
            return check_target(tsegs[0], repo, None, "");
        }
        if tsegs.len() >= 4 && tsegs[2].eq_ignore_ascii_case("tree") {
            let repo = tsegs[1]
                .strip_suffix(".git")
                .or_else(|| tsegs[1].strip_suffix(".GIT"))
                .unwrap_or(tsegs[1]);
            return check_target(tsegs[0], repo, Some(tsegs[3]), &tsegs[4..].join("/"));
        }
    }

    if let Some(rest_lower) = lower
        .strip_prefix("https://skills.sh/")
        .or_else(|| lower.strip_prefix("http://skills.sh/"))
    {
        let orig_rest = text[text.len() - rest_lower.len()..].trim_end_matches('/');
        let segs: Vec<&str> = orig_rest.split('/').collect();
        if segs.len() == 2 || segs.len() == 3 {
            let slug_ok = |s: &str| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
            };
            if slug_ok(segs[0]) && slug_ok(segs[1]) && segs.get(2).is_none_or(|s| slug_ok(s)) {
                let skill_valid = segs.get(2).is_none_or(|sk| {
                    !sk.is_empty()
                        && sk.split('-').all(|part| {
                            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric())
                        })
                });
                if segs[0] == "."
                    || segs[0] == ".."
                    || segs[1] == "."
                    || segs[1] == ".."
                    || !skill_valid
                {
                    return Err("that does not look like a skills.sh repository or skill URL");
                }
                return Ok(());
            }
        }
    }

    let short: Vec<&str> = text.split('/').collect();
    if short.len() == 2 && is_owner_or_repo(short[0]) && is_owner_or_repo(short[1]) {
        return Ok(());
    }

    Err(invalid)
}

/// Route table for standalone F06 routes.
///
/// NOTE: `PUT /api/bots/order` MUST appear before `bots::ROUTES` if it shared a method, though
/// `bots::ROUTES` only uses `GET/PATCH/DELETE` on `/api/bots/{id}`. Placing `bot_settings::ROUTES`
/// before `bots::ROUTES` keeps `/api/bots/order` crystal clear.
pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "PUT /api/bots/order",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Lit("order")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| {
            app.put_bots_order(req.body_slice(), &req.viewer)
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/read",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("read")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_read(
                p[0],
                req.body_slice(),
                &req.viewer,
                req.is_paired_session,
                req.is_admin,
                req.companion,
            )
        }),
    },
    RouteSpec {
        label: "PATCH /api/bots/{id}/profile",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("profile")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.patch_bot_profile_route(p[0], req.body_slice(), &req.viewer)
        }),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/soul",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("soul")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, p| app.get_bot_soul(p[0])),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/soul/apply-file",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("soul"),
            Seg::Lit("apply-file"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_soul_apply_file(p[0], req.body_slice(), &req.viewer)
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/soul/discard-file",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("soul"),
            Seg::Lit("discard-file"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_soul_discard_file(p[0], req.body_slice(), &req.viewer)
        }),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/history",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("history")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.get_bot_history(p[0], req.query)),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/history/rollback",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("history"),
            Seg::Lit("rollback"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_history_rollback(p[0], req.body_slice(), &req.viewer)
        }),
    },
    RouteSpec {
        label: "PATCH /api/bots/{id}/model",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("model")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| {
            app.patch_bot_model(p[0], req.body_slice(), req.is_paired_session, req.companion)
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/always-allow",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("always-allow")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_always_allow(
                p[0],
                req.body_slice(),
                &req.viewer,
                req.is_paired_session,
                req.is_admin,
                req.companion,
                req.actor_key.as_deref(),
            )
        }),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/command-allowlist",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("command-allowlist")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.handle_command_allowlist(
                "GET",
                p[0],
                None,
                req.query,
                req.body_slice(),
                req.is_paired_session,
                req.is_admin,
                req.is_service,
            )
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/command-allowlist",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("command-allowlist")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.handle_command_allowlist(
                "POST",
                p[0],
                None,
                req.query,
                req.body_slice(),
                req.is_paired_session,
                req.is_admin,
                req.is_service,
            )
        }),
    },
    RouteSpec {
        label: "DELETE /api/bots/{id}/command-allowlist",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("command-allowlist")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.handle_command_allowlist(
                "DELETE",
                p[0],
                None,
                req.query,
                req.body_slice(),
                req.is_paired_session,
                req.is_admin,
                req.is_service,
            )
        }),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/command-allowlist/{ruleId}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("command-allowlist"),
            Seg::Id,
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.handle_command_allowlist(
                "GET",
                p[0],
                Some(p[1]),
                req.query,
                req.body_slice(),
                req.is_paired_session,
                req.is_admin,
                req.is_service,
            )
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/command-allowlist/{ruleId}",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("command-allowlist"),
            Seg::Id,
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.handle_command_allowlist(
                "POST",
                p[0],
                Some(p[1]),
                req.query,
                req.body_slice(),
                req.is_paired_session,
                req.is_admin,
                req.is_service,
            )
        }),
    },
    RouteSpec {
        label: "DELETE /api/bots/{id}/command-allowlist/{ruleId}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("command-allowlist"),
            Seg::Id,
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.handle_command_allowlist(
                "DELETE",
                p[0],
                Some(p[1]),
                req.query,
                req.body_slice(),
                req.is_paired_session,
                req.is_admin,
                req.is_service,
            )
        }),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/overview",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("overview")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, p| app.get_bot_overview(p[0])),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/system-prompt",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("system-prompt")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, p| app.get_bot_system_prompt(p[0])),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/avatar/generate",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("avatar"),
            Seg::Lit("generate"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_bot_avatar_generate(p[0], req.body_slice())
        }),
    },
    RouteSpec {
        label: "GET /api/bot-defaults",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bot-defaults")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_bot_defaults(req.query)),
    },
    RouteSpec {
        label: "POST /api/bot-defaults/skills/preview",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bot-defaults"),
            Seg::Lit("skills"),
            Seg::Lit("preview"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| {
            app.post_bot_defaults_skills_preview(req.body_slice())
        }),
    },
    RouteSpec {
        label: "GET /api/bot-presets",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bot-presets")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, _| app.get_bot_presets()),
    },
    RouteSpec {
        label: "DELETE /api/bot-presets/{id}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bot-presets"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, p| app.delete_bot_preset(p[0])),
    },
    RouteSpec {
        label: "POST /api/local-computer/interrupt",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("local-computer"), Seg::Lit("interrupt")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| {
            app.post_local_computer_interrupt(req.content_type.as_deref())
        }),
    },
];

impl App {
    /// `PUT /api/bots/order` (`server/routes/bot-order.ts`).
    fn put_bots_order(&self, body: BodySlice<'_>, viewer: &Viewer) -> Answer {
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let bot_ids: Option<Vec<String>> = body
            .as_object()
            .filter(|o| o.keys().all(|k| k == "botIds"))
            .and_then(|o| o.get("botIds"))
            .and_then(Value::as_array)
            .and_then(|arr| {
                if arr.is_empty() {
                    return None;
                }
                let mut seen = HashSet::with_capacity(arr.len());
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let s = item.as_str().filter(|s| !s.is_empty())?;
                    if !seen.insert(s) {
                        return None;
                    }
                    out.push(s.to_owned());
                }
                Some(out)
            });
        let Some(bot_ids) = bot_ids else {
            return refuse(400, "botIds must be a non-empty array of distinct bot ids");
        };
        let mut store = self.store();
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        for id in &bot_ids {
            let Some(bot) = store.bot(id) else {
                return refuse(400, &format!("unknown bot: {id}"));
            };
            if !visible.bot(bot) {
                return refuse(400, &format!("unknown bot: {id}"));
            }
        }
        let bots = match store.reorder_bots(&bot_ids) {
            Ok(Some(bots)) => bots,
            Ok(None) => return refuse(400, "botIds must be a non-empty array of distinct bot ids"),
            Err(error) => return failed(error),
        };
        let visible_after = VisibleSet::new(&bots, viewer.clone());
        let shown: Vec<Value> = bots
            .iter()
            .filter(|bot| visible_after.bot(bot))
            .filter_map(|bot| get_str(bot, "id").map(|id| json!(id)))
            .collect();
        json_answer(200, json!({ "botIds": shown }))
    }

    /// `POST /api/bots/{id}/read` (`server/routes/bot-settings.ts:170-188`).
    fn post_bot_read(
        &self,
        bot_id: &str,
        body: BodySlice<'_>,
        viewer: &Viewer,
        is_paired_session: bool,
        is_admin: bool,
        companion: bool,
    ) -> Answer {
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let thread_param = body.as_object().and_then(|o| o.get("threadId"));
        let mut store = self.store();
        if let Err(answer) = check_pinned_client_thread(
            &store,
            bot_id,
            thread_param.is_some(),
            is_paired_session,
            companion,
        ) {
            return answer;
        }
        let current = match requested_task_bot(&store, bot_id, thread_param) {
            Ok(bot) => bot,
            Err(answer) => return answer,
        };
        let thread_id = get_str(&current, "threadId").unwrap_or("").to_owned();
        let cursor = match store.read_cursor(&thread_id) {
            Ok(c) => c,
            Err(error) => return failed(error),
        };
        let task = store.task_by_thread(bot_id, &thread_id);
        let was_unread = task.is_some_and(|t| truthy(get(t, "unread")));
        let prev_last_read = task.and_then(|t| get_str(t, "lastReadMessageId"));
        let changed = was_unread || (cursor.is_some() && prev_last_read != cursor.as_deref());
        if changed {
            let mut patch = obj(json!({ "unread": false }));
            if let Some(id) = &cursor {
                patch.insert("lastReadMessageId".into(), json!(id));
            }
            if let Err(error) = store.patch_task(bot_id, &thread_id, &patch) {
                return failed(error);
            }
        }
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        if let Err(error) = store.read_thread_notifications_for(&thread_id, &visible, is_admin) {
            return failed(error);
        }
        let Some(updated) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        let full_wired = clean_bot_obj(&store.wire_bot(&updated, None));
        if changed {
            store.broadcast(json!({ "kind": "bot", "bot": Value::Object(full_wired.clone()) }));
        }
        let shown = visible.member_bot(full_wired);
        json_answer(200, json!({ "bot": Value::Object(shown) }))
    }

    /// `PATCH /api/bots/{id}/profile` (`server/routes/bot-settings.ts:105-127`).
    fn patch_bot_profile_route(
        &self,
        bot_id: &str,
        body: BodySlice<'_>,
        viewer: &Viewer,
    ) -> Answer {
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Some(body_obj) = body.as_object() else {
            return refuse(400, "body must be a JSON object");
        };
        let parsed = match parse_profile_patch_opts(body_obj, true) {
            Ok(patch) => patch,
            Err(error) => return refuse(400, &error),
        };
        if let Some(url) = get_str(&parsed, "avatarUrl").filter(|s| !s.is_empty())
            && !self.stored_avatar_exists(url)
        {
            return refuse(400, "avatarUrl must reference an existing stored image");
        }
        let mut store = self.store();
        let Some(existing) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        let before = profile_snapshot(&existing);
        if let Err(error) = store.patch_bot_profile(bot_id, &parsed) {
            return failed(error);
        }
        let Some(updated) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        record_profile_change_as(
            &store.data_dir,
            bot_id,
            "user",
            "api",
            &before,
            &profile_snapshot(&updated),
        );
        let full_wired = clean_bot_obj(&store.wire_bot(&updated, None));
        store.broadcast(json!({ "kind": "bot", "bot": Value::Object(full_wired.clone()) }));
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        let shown = visible.member_bot(full_wired);
        json_answer(200, json!({ "bot": Value::Object(shown) }))
    }

    /// `GET /api/bots/{id}/soul` (`server/index.ts:14579-14594`).
    fn get_bot_soul(&self, bot_id: &str) -> Answer {
        let store = self.store();
        let Some(bot) = store.bot(bot_id) else {
            return refuse(404, NO_SUCH_BOT);
        };
        let soul = get_str(bot, "soul").unwrap_or("");
        let hash = get_str(bot, "soulHash").unwrap_or("");
        let drift = match read_soul_drift(&store.data_dir, bot_id, soul, hash) {
            Ok(d) => d,
            Err((status, message)) => return refuse(status, &message),
        };
        let mut out = obj(json!({
            "soul": soul,
            "revision": profile_revision(bot),
            "bytes": soul.len(),
            "limit": SOUL_MAX_BYTES,
            "file": soul_file_path(&store.data_dir, bot_id).to_string_lossy(),
            "drift": matches!(drift, SoulDrift::Drifted(_)),
        }));
        if let SoulDrift::Drifted(file_text) = drift {
            out.insert("fileText".into(), json!(file_text));
        }
        json_answer(200, Value::Object(out))
    }

    /// `POST /api/bots/{id}/soul/apply-file` (`server/index.ts:14595-14618`).
    fn post_bot_soul_apply_file(
        &self,
        bot_id: &str,
        body: BodySlice<'_>,
        viewer: &Viewer,
    ) -> Answer {
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let mut store = self.store();
        let Some(bot) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        let expected_rev = body.get("expectedRevision").and_then(Value::as_str);
        if expected_rev != Some(profile_revision(&bot).as_str()) {
            return refuse(409, "This bot's profile changed; reload and look again");
        }
        let soul = get_str(&bot, "soul").unwrap_or("");
        let hash = get_str(&bot, "soulHash").unwrap_or("");
        let drift = match read_soul_drift(&store.data_dir, bot_id, soul, hash) {
            Ok(d) => d,
            Err((status, message)) => return refuse(status, &message),
        };
        let SoulDrift::Drifted(file_text) = drift else {
            return refuse(409, "SOUL.md matches the record; nothing to apply");
        };
        if body.get("fileText").and_then(Value::as_str) != Some(file_text.as_str()) {
            return refuse(
                409,
                "SOUL.md changed since you read it; reload and look again",
            );
        }
        let parsed = match parse_profile_patch(&obj(json!({ "soul": file_text }))) {
            Ok(p) => p,
            Err(error) => return refuse(400, &error),
        };
        let before = profile_snapshot(&bot);
        let next_soul = get_str(&parsed, "soul").unwrap_or("");
        let updated = match store.set_soul(bot_id, next_soul) {
            Ok(Some(b)) => b,
            Ok(None) => return refuse(404, NO_SUCH_BOT),
            Err(error) => return failed(error),
        };
        record_profile_change_as(
            &store.data_dir,
            bot_id,
            "file",
            "ui",
            &before,
            &profile_snapshot(&updated),
        );
        let full_wired = clean_bot_obj(&store.wire_bot(&updated, None));
        store.broadcast(json!({ "kind": "bot", "bot": Value::Object(full_wired.clone()) }));
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        json_answer(
            200,
            json!({ "bot": Value::Object(visible.member_bot(full_wired)) }),
        )
    }

    /// `POST /api/bots/{id}/soul/discard-file` (`server/index.ts:14619-14636`).
    fn post_bot_soul_discard_file(
        &self,
        bot_id: &str,
        body: BodySlice<'_>,
        viewer: &Viewer,
    ) -> Answer {
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let mut store = self.store();
        let Some(bot) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        let expected_rev = body.get("expectedRevision").and_then(Value::as_str);
        if expected_rev != Some(profile_revision(&bot).as_str()) {
            return refuse(409, "This bot's profile changed; reload and look again");
        }
        let soul = get_str(&bot, "soul").unwrap_or("");
        let hash = get_str(&bot, "soulHash").unwrap_or("");
        let drift = match read_soul_drift(&store.data_dir, bot_id, soul, hash) {
            Ok(d) => d,
            Err((status, message)) => return refuse(status, &message),
        };
        match drift {
            SoulDrift::Drifted(file_text)
                if body.get("fileText").and_then(Value::as_str) == Some(file_text.as_str()) => {}
            _ => {
                return refuse(
                    409,
                    "SOUL.md changed since you read it; reload and look again",
                );
            }
        }
        if let Err(error) = write_soul_mirror(&store.data_dir, bot_id, soul) {
            return failed(error);
        }
        if let Err(error) = store.patch_bot(bot_id, &obj(json!({ "soulDrift": false }))) {
            return failed(error);
        }
        let updated = store.bot(bot_id).cloned().unwrap_or(bot);
        let full_wired = clean_bot_obj(&store.wire_bot(&updated, None));
        store.broadcast(json!({ "kind": "bot", "bot": Value::Object(full_wired.clone()) }));
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        json_answer(
            200,
            json!({ "bot": Value::Object(visible.member_bot(full_wired)) }),
        )
    }

    /// `GET /api/bots/{id}/history` (`server/index.ts:14650-14667`).
    fn get_bot_history(&self, bot_id: &str, query: &str) -> Answer {
        let store = self.store();
        let Some(bot) = store.bot(bot_id) else {
            return refuse(404, NO_SUCH_BOT);
        };
        let raw_limit = param(query, "limit")
            .and_then(|s| openmausbot_runtime::js::to_number(&s))
            .filter(|n| n.is_finite() && *n != 0.0)
            .map(|n| n.clamp(1.0, 500.0) as usize)
            .unwrap_or(100);
        let full = param(query, "full").as_deref() == Some("1");
        let view_changes = param(query, "view").as_deref() == Some("changes");
        let raw_rows = read_history(&store.data_dir, bot_id, raw_limit);
        let rows: Vec<Value> = if view_changes {
            soul_changes(bot_id, &raw_rows)
        } else {
            raw_rows
                .into_iter()
                .map(|mut row| {
                    if !full && get_str(&row, "field") == Some("soul") {
                        row.shift_remove("before");
                        row.shift_remove("after");
                    }
                    Value::Object(row)
                })
                .collect()
        };
        json_answer(
            200,
            json!({ "rows": rows, "revision": profile_revision(bot) }),
        )
    }

    /// `POST /api/bots/{id}/history/rollback` (`server/index.ts:14668-14695`).
    fn post_bot_history_rollback(
        &self,
        bot_id: &str,
        body: BodySlice<'_>,
        viewer: &Viewer,
    ) -> Answer {
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let mut store = self.store();
        let Some(bot) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        if body.get("expectedRevision").and_then(Value::as_str)
            != Some(profile_revision(&bot).as_str())
        {
            return refuse(
                409,
                "This bot's profile changed; reload history before undoing",
            );
        }
        let target_id = body.get("id").and_then(Value::as_str);
        let row = target_id.and_then(|id| {
            read_history(&store.data_dir, bot_id, usize::MAX)
                .into_iter()
                .find(|r| get_str(r, "id") == Some(id) && get_str(r, "field") == Some("soul"))
        });
        let Some(row) = row else {
            return refuse(400, "rollback is available for SOUL.md entries only");
        };
        let Some(before_soul) = get_str(&row, "before") else {
            return refuse(400, "rollback is available for SOUL.md entries only");
        };
        if !get_bool(&row, "canRestore") {
            let reason = get_str(&row, "restoreUnavailableReason").unwrap_or(
                "This version is missing exact text or contains redacted sensitive text and cannot be restored.",
            );
            return refuse(400, reason);
        }
        let parsed = match parse_profile_patch(&obj(json!({ "soul": before_soul }))) {
            Ok(p) => p,
            Err(error) => return refuse(400, &error),
        };
        let before = profile_snapshot(&bot);
        let next_soul = get_str(&parsed, "soul").unwrap_or("");
        let updated = match store.set_soul(bot_id, next_soul) {
            Ok(Some(b)) => b,
            Ok(None) => return refuse(404, NO_SUCH_BOT),
            Err(error) => return failed(error),
        };
        record_profile_change_as(
            &store.data_dir,
            bot_id,
            "user",
            "rollback",
            &before,
            &profile_snapshot(&updated),
        );
        let full_wired = clean_bot_obj(&store.wire_bot(&updated, None));
        store.broadcast(json!({ "kind": "bot", "bot": Value::Object(full_wired.clone()) }));
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        json_answer(
            200,
            json!({ "bot": Value::Object(visible.member_bot(full_wired)) }),
        )
    }

    /// `POST /api/bots/{id}/always-allow` (`server/routes/bot-settings.ts:210-243`).
    #[allow(clippy::too_many_arguments)]
    fn post_bot_always_allow(
        &self,
        bot_id: &str,
        body: BodySlice<'_>,
        viewer: &Viewer,
        is_paired_session: bool,
        is_admin: bool,
        companion: bool,
        actor_key: Option<&str>,
    ) -> Answer {
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let thread_param = body.as_object().and_then(|o| o.get("threadId"));
        let mut store = self.store();
        if let Err(answer) = check_pinned_client_thread(
            &store,
            bot_id,
            thread_param.is_some(),
            is_paired_session,
            companion,
        ) {
            return answer;
        }
        let allow_key = body.get("allowKey").and_then(Value::as_str).unwrap_or("");
        let bot = match requested_task_bot(&store, bot_id, thread_param) {
            Ok(b) => b,
            Err(answer) => return answer,
        };
        if allow_key.is_empty() {
            return refuse(400, "allowKey required");
        }
        let thread_id = get_str(&bot, "threadId").unwrap_or("").to_owned();
        let pending_req_id = match store.messages_for(&thread_id) {
            Ok(messages) => messages.iter().find_map(|msg| {
                let card = get(msg, "card")?.as_object()?;
                let req_id = get_str(card, "requestId").filter(|s| !s.is_empty())?;
                if !truthy(get(card, "answered"))
                    && get(card, "dismissed") != Some(&Value::Bool(true))
                    && get_str(card, "allowKey") == Some(allow_key)
                {
                    Some(req_id.to_owned())
                } else {
                    None
                }
            }),
            Err(error) => return failed(error),
        };
        if pending_req_id.is_none() {
            return refuse(409, "that grant is not on a pending approval for this bot");
        }
        // `cardAnswerRefusal` on a personal server: loopback or admin may always approve;
        // non-admin paired session may approve only if they started the thread.
        if is_paired_session && !is_admin {
            let starter = store.thread_starter(&thread_id);
            if starter.is_none() || starter != actor_key {
                return refuse(
                    403,
                    "Only the person who started this conversation or sent this request, or a workspace admin, can answer this card.",
                );
            }
        }
        let bot_allow = store
            .bot(bot_id)
            .and_then(|b| with_always_allow_key(b.get("alwaysAllow"), allow_key));
        let task_allow = with_always_allow_key(bot.get("alwaysAllow"), allow_key);
        let (Some(bot_allow), Some(task_allow)) = (bot_allow, task_allow) else {
            return user_error_answer(
                400,
                "serverError.bot.alwaysAllowFull",
                format!(
                    "This bot already always-allows {MAX_ALWAYS_ALLOW} tools. Remove one under Access in its settings, then try again."
                ),
                Some(json!({ "max": MAX_ALWAYS_ALLOW })),
            );
        };
        if let Err(error) = store.patch_bot(bot_id, &obj(json!({ "alwaysAllow": bot_allow }))) {
            return failed(error);
        }
        if let Err(error) = store.patch_task(
            bot_id,
            &thread_id,
            &obj(json!({ "alwaysAllow": task_allow })),
        ) {
            return failed(error);
        }
        let Some(updated) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        let full_wired = clean_bot_obj(&store.wire_bot(&updated, None));
        store.broadcast(json!({ "kind": "bot", "bot": Value::Object(full_wired.clone()) }));
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        json_answer(
            200,
            json!({ "bot": Value::Object(visible.member_bot(full_wired)) }),
        )
    }

    /// `GET/POST/DELETE /api/bots/{id}/command-allowlist[/{ruleId}]` (`server/routes/bot-settings.ts:189-209`).
    #[allow(clippy::too_many_arguments)]
    fn handle_command_allowlist(
        &self,
        method: &str,
        bot_id: &str,
        rule_id: Option<&str>,
        query: &str,
        body: BodySlice<'_>,
        is_paired_session: bool,
        is_admin: bool,
        is_service: bool,
    ) -> Answer {
        let can_manage = if is_paired_session {
            is_admin
        } else {
            !is_service
        };
        if !can_manage {
            return refuse(
                403,
                "Only the owner or an admin can manage command permissions.",
            );
        }
        let thread_param = param(query, "threadId").map(Value::String);
        let store = self.store();
        let bot = match requested_task_bot(&store, bot_id, thread_param.as_ref()) {
            Ok(b) => b,
            Err(answer) => return answer,
        };
        if method == "GET" && rule_id.is_none() {
            return self.command_allowlist_response(&store, &bot);
        }
        if method == "POST" && rule_id.is_none() {
            let parsed = match read_body(body) {
                Ok(b) => b,
                Err(answer) => return answer,
            };
            let Some(candidate) = command_allowlist_candidate(&parsed) else {
                return refuse(
                    400,
                    "Enter an exact command without secret values, an absolute working folder, and a provider.",
                );
            };
            // Configured engines are all `claudeAgent`, which is in `COMMAND_ALLOWLIST_DRIVERS`.
            let driver_kind = self
                .engines
                .get(&candidate.provider_instance_id)
                .map(|_| "claudeAgent");
            if !driver_kind.is_some_and(|k| COMMAND_ALLOWLIST_DRIVERS.contains(&k)) {
                return refuse(
                    400,
                    "This provider does not supply structured command approvals.",
                );
            }
            if let Err(error) = self.command_allowlist().add(bot_id, candidate) {
                return refuse(error.status, &error.message);
            }
            return self.command_allowlist_response(&store, &bot);
        }
        if method == "DELETE"
            && let Some(rid) = rule_id
        {
            if let Err(error) = self.command_allowlist().remove(bot_id, rid) {
                return refuse(error.status, &error.message);
            }
            return self.command_allowlist_response(&store, &bot);
        }
        refuse(405, "Unsupported command allowlist operation")
    }

    /// `commandAllowlistResponse(bot)` (`server/index.ts:1072-1085`).
    fn command_allowlist_response(&self, store: &Store, bot: &Obj) -> Answer {
        let bot_id = get_str(bot, "id").unwrap_or("");
        let thread_id = get_str(bot, "threadId").unwrap_or("");
        let instance_id = bot
            .get("modelSelection")
            .and_then(|m| m.get("instanceId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let supported = self.engines.contains_key(instance_id);
        let task = store.task_by_thread(bot_id, thread_id);
        let raw_cwd: Option<String> = match task.and_then(|t| get(t, "cwd")) {
            Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            _ => match get_str(bot, "cwd") {
                Some(c) => Some(c.to_owned()),
                None => {
                    let base = std::fs::canonicalize(&store.data_dir)
                        .unwrap_or_else(|_| store.data_dir.clone());
                    Some(
                        base.join("task-workspaces")
                            .join(bot_id)
                            .join(thread_id)
                            .to_string_lossy()
                            .into_owned(),
                    )
                }
            },
        };
        let cwd: Value = match raw_cwd {
            None => Value::Null,
            Some(path_str) => {
                let p = std::path::Path::new(&path_str);
                let resolved = if p.exists() {
                    std::fs::canonicalize(p)
                        .map(|r| r.to_string_lossy().into_owned())
                        .unwrap_or(path_str)
                } else {
                    path_str
                };
                Value::String(resolved)
            }
        };
        let rules = match self.command_allowlist().list(bot_id) {
            Ok(rules) => rules,
            Err(error) => return refuse(error.status, &error.message),
        };
        json_answer(
            200,
            json!({
                "rules": rules,
                "supported": supported,
                "context": {
                    "providerInstanceId": instance_id,
                    "cwd": cwd,
                },
            }),
        )
    }

    /// `GET /api/bots/{id}/overview` (`server/index.ts:14643-14648`, `2950-3013`).
    fn get_bot_overview(&self, bot_id: &str) -> Answer {
        let store = self.store();
        let Some(bot) = store.bot(bot_id) else {
            return refuse(404, NO_SUCH_BOT);
        };
        let thread_id = get_str(bot, "threadId").unwrap_or("");
        let instance_id = bot
            .get("modelSelection")
            .and_then(|m| m.get("instanceId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let engine_known = self.engines.contains_key(instance_id);
        let raw_mode = approval_mode_for(bot);
        let mode_str = raw_mode.as_str().unwrap_or("ask");
        let effective_mode = match bot
            .get("modelSelection")
            .and_then(Value::as_object)
            .and_then(|sel| supports_approval_mode_for_engine(self, sel, mode_str))
        {
            Some(true) => mode_str,
            _ => "ask",
        };
        let mut bot_with_mode = bot.clone();
        bot_with_mode.insert("approvalMode".into(), json!(effective_mode));
        let skills: Vec<OverviewSkill> = self
            .list_bot_skills(&store, bot, thread_id)
            .into_iter()
            .map(|s| OverviewSkill {
                name: get_str(&s, "name").unwrap_or("").to_owned(),
                description: get_str(&s, "description").unwrap_or("").to_owned(),
                enabled: get_bool(&s, "enabled"),
            })
            .collect();
        let recent: Vec<Value> = read_history(&store.data_dir, bot_id, 5)
            .into_iter()
            .filter_map(|r| {
                let at = crate::js::get_i64(&r, "at")?;
                let summary = get_str(&r, "summary")?.to_owned();
                Some(json!({ "at": at, "summary": summary }))
            })
            .collect();
        let section_peers = crate::roster::reachable_peers(&store.bots, bot).len();
        let all_departments = crate::roster::in_charge_of_every(bot, &store.sections());
        let cfg = self.live_config_json();
        let browser_enabled = cfg
            .pointer("/features/browser")
            .and_then(Value::as_bool)
            .unwrap_or(self.built_in_browser_enabled);
        match build_bot_overview(OverviewInput {
            bot: &bot_with_mode,
            skills: &skills,
            agents_mcp: engine_known,
            browser_mcp: engine_known,
            composio_mcp: engine_known,
            browser_enabled,
            cloud_home: false,
            section_peers,
            all_departments,
            recent,
        }) {
            Ok(body) => json_answer(200, body),
            Err(message) => refuse(500, &message),
        }
    }

    /// `GET /api/bots/{id}/system-prompt` (`server/index.ts:14637-14642`).
    fn get_bot_system_prompt(&self, bot_id: &str) -> Answer {
        let store = self.store();
        let Some(bot) = store.bot(bot_id) else {
            return refuse(404, NO_SUCH_BOT);
        };
        json_answer(200, self.preview_system_prompt(&store, bot))
    }

    /// `POST /api/bots/{id}/avatar/generate` (`server/routes/bot-settings.ts:74-104`).
    fn post_bot_avatar_generate(&self, bot_id: &str, body: BodySlice<'_>) -> Answer {
        let store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        drop(store);
        let parsed = match read_body(body) {
            Ok(b) => b,
            Err(answer) => return answer,
        };
        // `avatarGenerationRequestSchema = z.object({ prompt: z.string().trim().max(400).default("") })`
        let valid_prompt = match parsed.as_object() {
            Some(obj) => match obj.get("prompt") {
                None => true,
                Some(Value::String(s)) => utf16_len(trim(s)) <= 400,
                Some(_) => false,
            },
            None => false,
        };
        if !valid_prompt {
            return refuse(400, "prompt must be at most 400 characters");
        }
        let cfg = self.live_config_json();
        let primary_provider = cfg
            .pointer("/imageGen/primary/provider")
            .and_then(Value::as_str)
            .or_else(|| cfg.pointer("/imageGen/provider").and_then(Value::as_str))
            .unwrap_or("openai");
        let slot_configured = |provider: &str| -> bool {
            let key = |ptr: &str| {
                cfg.pointer(ptr)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !trim(s).is_empty())
            };
            match provider {
                "openai" => key("/imageGen/key"),
                "xai" => key("/xai/key"),
                "gemini" => key("/imageGen/geminiKey"),
                "openrouter" => key("/openrouter/key"),
                "custom" => key("/imageGen/customUrl"),
                _ => false,
            }
        };
        let missing_msg = |provider: &str| -> &'static str {
            match provider {
                "openai" => "Add an OpenAI image API key first",
                "xai" => "Add an xAI API key first",
                "gemini" => "Add a Gemini API key first",
                "openrouter" => "Add an OpenRouter API key first",
                "higgsfield" => "Connect Higgsfield in Plugins first",
                "custom" => "Set a valid custom image API URL and model first",
                _ => "Add an OpenAI image API key first",
            }
        };
        if slot_configured(primary_provider) {
            return Answer::NotPorted(
                "generating an avatar image with a configured image provider".to_owned(),
            );
        }
        let fallback_provider = cfg
            .pointer("/imageGen/fallback/provider")
            .and_then(Value::as_str);
        if let Some(fb) = fallback_provider {
            if slot_configured(fb) {
                return Answer::NotPorted(
                    "generating an avatar image with a configured fallback image provider"
                        .to_owned(),
                );
            }
            if fb != primary_provider {
                return refuse(
                    409,
                    &format!(
                        "{}; the base first failed: {}",
                        missing_msg(fb),
                        missing_msg(primary_provider)
                    ),
                );
            }
        }
        refuse(409, missing_msg(primary_provider))
    }

    /// `GET /api/bot-defaults` (`server/index.ts:14553-14557`).
    fn get_bot_defaults(&self, query: &str) -> Answer {
        if param(query, "checker").as_deref() == Some("1") {
            return Answer::NotPorted(
                "computing checkerModelSelection across configured engines (F15 ProviderRegistry)"
                    .to_owned(),
            );
        }
        let cfg = self.live_config_json();
        let defaults = match cfg.get("newBotDefaults") {
            Some(Value::Object(d)) => {
                let mut out = Obj::new();
                out.insert(
                    "profile".into(),
                    d.get("profile").cloned().unwrap_or_else(|| json!({})),
                );
                out.insert(
                    "memory".into(),
                    d.get("memory").cloned().unwrap_or_else(|| json!({})),
                );
                out.insert(
                    "skills".into(),
                    d.get("skills").cloned().unwrap_or_else(|| json!([])),
                );
                out.insert(
                    "routines".into(),
                    d.get("routines").cloned().unwrap_or_else(|| json!([])),
                );
                Value::Object(out)
            }
            _ => json!({ "profile": {}, "memory": {}, "skills": [], "routines": [] }),
        };
        let store = self.store();
        let suggested =
            words::pick_bot_name(store.bots.iter().filter_map(|bot| get_str(bot, "name")));
        let model_selection = Value::Object(store.default_selection.clone());
        json_answer(
            200,
            json!({
                "defaults": defaults,
                "modelSelection": model_selection,
                "suggestedName": suggested,
            }),
        )
    }

    /// `POST /api/bot-defaults/skills/preview` (`server/index.ts:14558-14577`).
    fn post_bot_defaults_skills_preview(&self, body: BodySlice<'_>) -> Answer {
        let parsed = match read_body(body) {
            Ok(b) => b,
            Err(answer) => return answer,
        };
        let js_type = |v: &Value| -> &'static str {
            match v {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            }
        };
        let mut issues: Vec<Value> = Vec::new();
        let source = match parsed.as_object() {
            None => {
                let received = js_type(&parsed);
                issues.push(json!({
                    "expected": "object",
                    "code": "invalid_type",
                    "path": [],
                    "message": format!("Invalid input: expected object, received {received}"),
                }));
                None
            }
            Some(obj) => {
                let src = match obj.get("source") {
                    None => {
                        issues.push(json!({
                            "expected": "string",
                            "code": "invalid_type",
                            "path": ["source"],
                            "message": "Invalid input: expected string, received undefined",
                        }));
                        None
                    }
                    Some(Value::String(s)) => {
                        let len = s.chars().count();
                        if len < 1 {
                            issues.push(json!({
                                "origin": "string",
                                "code": "too_small",
                                "minimum": 1,
                                "inclusive": true,
                                "path": ["source"],
                                "message": "Too small: expected string to have >=1 characters",
                            }));
                            None
                        } else if len > 2000 {
                            issues.push(json!({
                                "origin": "string",
                                "code": "too_big",
                                "maximum": 2000,
                                "inclusive": true,
                                "path": ["source"],
                                "message": "Too big: expected string to have <=2000 characters",
                            }));
                            None
                        } else {
                            Some(s.as_str())
                        }
                    }
                    Some(other) => {
                        let received = js_type(other);
                        issues.push(json!({
                            "expected": "string",
                            "code": "invalid_type",
                            "path": ["source"],
                            "message": format!("Invalid input: expected string, received {received}"),
                        }));
                        None
                    }
                };
                let extra: Vec<&str> = obj
                    .keys()
                    .filter(|k| k.as_str() != "source")
                    .map(String::as_str)
                    .collect();
                if !extra.is_empty() {
                    issues.push(json!({
                        "code": "unrecognized_keys",
                        "keys": extra,
                        "path": [],
                        "message": crate::zod::unrecognized_keys(&extra),
                    }));
                }
                src
            }
        };
        if !issues.is_empty() {
            let formatted = serde_json::to_string_pretty(&issues).unwrap_or_default();
            return refuse(400, &formatted);
        }
        let source = source.unwrap_or("");
        if let Err(err) = validate_skill_source(source) {
            return refuse(422, err);
        }
        Answer::NotPorted("fetching a remote skill preview from GitHub or skills.sh".to_owned())
    }

    /// `GET /api/bot-presets` (`server/routes/bot-presets.ts:11-13`).
    fn get_bot_presets(&self) -> Answer {
        let store = self.store();
        let presets = list_bot_presets(&store.data_dir);
        json_answer(200, json!({ "presets": presets }))
    }

    /// `DELETE /api/bot-presets/{id}` (`server/routes/bot-presets.ts:14-19`).
    fn delete_bot_preset(&self, id: &str) -> Answer {
        let store = self.store();
        match remove_file_preset(&store.data_dir, id) {
            Ok(RemovePresetOutcome::Removed) => json_answer(200, json!({ "ok": true })),
            Ok(RemovePresetOutcome::NotFound) => refuse(404, PRESET_UNAVAILABLE_MESSAGE),
            Ok(RemovePresetOutcome::Organization) => refuse(409, ORG_PRESET_REMOVE_MESSAGE),
            Err(error) => failed(error),
        }
    }

    /// `PATCH /api/bots/{id}/model` (`server/routes/bot-settings.ts:128-169`).
    fn patch_bot_model(
        &self,
        bot_id: &str,
        body: BodySlice<'_>,
        is_paired_session: bool,
        companion: bool,
    ) -> Answer {
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        if let Value::Object(ref map) = body
            && let Some(unsupported) = map
                .keys()
                .find(|k| !matches!(k.as_str(), "instanceId" | "model" | "effort" | "variant"))
        {
            return refuse(400, &format!("unsupported model field: {unsupported}"));
        }
        let store = self.store();
        let Some(existing) = store.bot(bot_id) else {
            return refuse(404, NO_SUCH_BOT);
        };
        if let Err(ans) =
            check_pinned_client_thread(&store, bot_id, false, is_paired_session, companion)
        {
            return ans;
        }
        let selected = match requested_task_bot(&store, bot_id, None) {
            Ok(task_bot) => task_bot,
            Err(ans) => return ans,
        };
        if truthy(get(existing, "approvalGrant")) {
            return refuse(
                409,
                "wait for the approval-level change to finish before changing models",
            );
        }
        let selected_thread_id = get_str(&selected, "threadId").unwrap_or("");
        let busy = store.thread_busy(bot_id, selected_thread_id);
        let cur_sel = get(&selected, "modelSelection").and_then(Value::as_object);
        match checked_model_selection(self, &body, cur_sel.map(|s| (s, busy)), true) {
            ModelCheckResult::Refuse(ans) => ans,
            ModelCheckResult::NotPorted(reason) => Answer::NotPorted(reason),
            ModelCheckResult::Ok(_) => Answer::NotPorted(
                "checking model availability against the provider catalog (F15 ProviderRegistry)"
                    .to_owned(),
            ),
        }
    }

    /// `POST /api/local-computer/interrupt` (`server/routes/bot-lifecycle.ts:31-58`).
    fn post_local_computer_interrupt(&self, content_type: Option<&str>) -> Answer {
        let ct = content_type.unwrap_or("").to_ascii_lowercase();
        if !ct.starts_with("application/json") {
            return refuse(415, "content-type must be application/json");
        }
        self.interrupt_local_computer_bots();
        json_answer(200, json!({ "ok": true }))
    }
}
