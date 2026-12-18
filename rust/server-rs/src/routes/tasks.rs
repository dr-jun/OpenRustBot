//! Bot thread/task routes (`server/routes/tasks.ts`, `server/routes/threads.ts`).

use openmausbot_storage::bulk_delete::bulk_delete_thread_ids;
use serde_json::{Value, json};

use crate::bot_cwd::validate_bot_cwd;
use crate::js::{Obj, clean_bot_obj, get, get_str, trim, truthy, undefined, utf16_len};
use crate::prompt::parse_surface;
use crate::store::is_project_emoji;
use crate::turn::{App, close_open_approvals};
use crate::visibility::{Viewer, VisibleSet};
use crate::wire::approval_mode_for;
use crate::words;

use super::bot_settings::{
    ModelCheckResult, checked_model_selection, supports_approval_mode_for_engine,
};
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{
    Answer, BodySlice, NO_SUCH_BOT, failed, is_timestamp, json_answer, param, read_body, refuse,
};

/// The settings a thread's `PATCH` knows (`allowed` in `server/routes/tasks.ts`).
const TASK_PATCH_ALLOWED: [&str; 16] = [
    "title",
    "projectId",
    "modelSelection",
    "updateBotDefault",
    "resetApprovalToAsk",
    "approvalMode",
    "autoApprove",
    "requireAvailableModel",
    "pinnedMessageId",
    "acknowledgeLocalAuto",
    "archivedAt",
    "pinned",
    "snoozedUntil",
    "surface",
    "refreshPermissions",
    "link",
];

fn parse_task_approval_mode(value: &Value) -> Option<&'static str> {
    match value.as_str()? {
        "ask" => Some("ask"),
        "edits" => Some("edits"),
        "auto" => Some("auto"),
        "full" => Some("full"),
        "custom" => Some("custom"),
        _ => None,
    }
}

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "PATCH /api/bots/{id}/projects/order",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("projects"),
            Seg::Lit("order"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.reorder_projects(p[0], req.body_slice(), &req.viewer)
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/projects",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("projects")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.save_project(p[0], None, req.body_slice(), &req.viewer)
        }),
    },
    RouteSpec {
        label: "PATCH /api/bots/{id}/projects/{projectId}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("projects"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.save_project(p[0], Some(p[1]), req.body_slice(), &req.viewer)
        }),
    },
    RouteSpec {
        label: "DELETE /api/bots/{id}/projects/{projectId}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("projects"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.delete_project(p[0], p[1], &req.viewer)),
    },
    RouteSpec {
        label: "PATCH /api/bots/{id}/tasks/{thread}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("tasks"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.patch_task(
                p[0],
                p[1],
                req.body_slice(),
                &req.viewer,
                req.is_paired_session,
                req.is_admin,
                req.has_origin,
            )
        }),
    },
    RouteSpec {
        label: "DELETE /api/bots/{id}/tasks/{thread}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("tasks"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.delete_task(p[0], p[1], &req.viewer)),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/tasks/{thread}/forks",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("tasks"),
            Seg::Id,
            Seg::Lit("forks"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.fork_task(
                p[0],
                p[1],
                req.body_slice(),
                &req.viewer,
                req.actor_key.as_deref(),
            )
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/tasks",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("tasks")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.create_task(
                p[0],
                req.body_slice(),
                &req.viewer,
                req.is_paired_session,
                req.is_admin,
                req.actor_key.as_deref(),
            )
        }),
    },
    // Before `POST /api/bots/{id}/tasks/{thread}`, as in the original's table: "delete" is no thread to open.
    RouteSpec {
        label: "POST /api/bots/{id}/tasks/delete",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("tasks"),
            Seg::Lit("delete"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.delete_tasks(p[0], req.body_slice(), &req.viewer)
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/tasks/{thread}",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("tasks"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.open_task(p[0], p[1], req.query, &req.viewer, req.is_admin)
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/tasks/{thread}/title",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("tasks"),
            Seg::Id,
            Seg::Lit("title"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, p| app.regenerate_task_title(p[0], p[1])),
    },
];

impl App {
    /// `PATCH /api/bots/{id}/tasks/{thread}` (`server/routes/tasks.ts:266-414`).
    #[allow(clippy::too_many_arguments)]
    fn patch_task(
        &self,
        bot_id: &str,
        thread_id: &str,
        body: BodySlice<'_>,
        viewer: &Viewer,
        is_paired_session: bool,
        is_admin: bool,
        has_origin: bool,
    ) -> Answer {
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Some(body) = body.as_object() else {
            return refuse(400, "body must be a JSON object");
        };
        let mut store = self.store();
        let Some(current) = store.project_bot_for_task(bot_id, thread_id) else {
            return refuse(404, "no such task");
        };
        if body
            .keys()
            .any(|key| !TASK_PATCH_ALLOWED.contains(&key.as_str()))
        {
            return refuse(400, "unsupported thread setting");
        }
        if body.get("updateBotDefault") == Some(&Value::Bool(true)) && !is_admin {
            return json_answer(
                403,
                json!({
                    "error": "forbidden: this session may change this thread's model, not the bot's default (needs the admin scope)",
                    "errorKey": "serverError.model.defaultAdmin",
                }),
            );
        }
        for key in [
            "requireAvailableModel",
            "acknowledgeLocalAuto",
            "updateBotDefault",
            "resetApprovalToAsk",
        ] {
            if body.get(key).is_some_and(|v| !v.is_boolean()) {
                return refuse(400, &format!("{key} must be a boolean"));
            }
        }
        let require_available_model = body.get("requireAvailableModel") == Some(&Value::Bool(true));
        let update_bot_default = body.get("updateBotDefault") == Some(&Value::Bool(true));
        let reset_approval_to_ask = body.get("resetApprovalToAsk") == Some(&Value::Bool(true));
        if require_available_model && !body.contains_key("modelSelection") {
            return refuse(400, "requireAvailableModel requires modelSelection");
        }
        if update_bot_default && !body.contains_key("modelSelection") {
            return refuse(400, "updateBotDefault requires modelSelection");
        }
        if reset_approval_to_ask
            && (!body.contains_key("modelSelection")
                || body
                    .get("approvalMode")
                    .is_some_and(|m| m.as_str() != Some("ask"))
                || body.get("autoApprove") == Some(&Value::Bool(true)))
        {
            return refuse(
                400,
                "resetApprovalToAsk requires a model selection and cannot be combined with another approval mode",
            );
        }
        if let Some(rp) = body.get("refreshPermissions")
            && rp != &Value::Bool(true)
        {
            return refuse(400, "refreshPermissions must be true");
        }
        if body.get("refreshPermissions") == Some(&Value::Bool(true)) {
            if body
                .keys()
                .any(|k| k != "refreshPermissions" && k != "acknowledgeLocalAuto")
            {
                return refuse(
                    400,
                    "refreshPermissions cannot be combined with other thread settings",
                );
            }
            let Some(profile) = store.bot(bot_id).cloned() else {
                return refuse(404, NO_SUCH_BOT);
            };
            if get(&profile, "approvalGrant").is_some() {
                return refuse(409, "the bot's approval mode is still being confirmed");
            }
            let mut without_grant = profile.clone();
            without_grant.insert("approvalGrant".into(), undefined());
            let next_mode_val = approval_mode_for(&without_grant);
            let next_mode = next_mode_val.as_str().unwrap_or("ask");
            if next_mode == "custom" {
                return refuse(403, "Refresh Custom access from the packaged desktop app");
            }
            let cur_mode_val = approval_mode_for(&current);
            let cur_mode = cur_mode_val.as_str().unwrap_or("ask");
            if cur_mode == "custom" {
                return refuse(
                    403,
                    "Leaving Custom approval requires the packaged desktop app",
                );
            }
            if let Some(sel) = current.get("modelSelection").and_then(Value::as_object) {
                match supports_approval_mode_for_engine(self, sel, next_mode) {
                    Some(true) => {}
                    Some(false) => {
                        return refuse(
                            400,
                            "This provider does not support the selected approval level",
                        );
                    }
                    None => {
                        return Answer::NotPorted(
                            "refreshing permissions on a non-claudeAgent thread engine".to_owned(),
                        );
                    }
                }
            }
            if next_mode == "auto"
                && get_str(&current, "computer") == Some("local")
                && cur_mode != "auto"
                && body.get("acknowledgeLocalAuto") != Some(&Value::Bool(true))
            {
                return refuse(
                    400,
                    "Auto mode on this computer requires confirming the warning first (acknowledgeLocalAuto)",
                );
            }
            let widens_mode = approval_mode_rs::port::approval_mode_widens(
                Value::String(cur_mode.to_owned()),
                Value::String(next_mode.to_owned()),
            )
            .unwrap_or(false);
            let current_allow: std::collections::HashSet<&str> = current
                .get("alwaysAllow")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let widens_allow = profile
                .get("alwaysAllow")
                .and_then(Value::as_array)
                .is_some_and(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .any(|k| !current_allow.contains(k))
                });
            if next_mode != "full"
                && (widens_mode || widens_allow)
                && !is_paired_session
                && !self.desktop_managed
                && !has_origin
                && store.bots.iter().any(|b| truthy(get(b, "busy")))
            {
                return refuse(
                    409,
                    "Change approval mode from the app or a paired device while bots are working.",
                );
            }
            let task = match store.refresh_task_permissions(bot_id, thread_id) {
                Ok(Some(t)) => t,
                Ok(None) => return refuse(404, "no such task"),
                Err(error) => return failed(error),
            };
            let wired = store.wire_task_of(bot_id, &task);
            let visible = VisibleSet::new(&store.bots, viewer.clone());
            return match store.public_bot_for(bot_id, &visible) {
                Ok(bot) => json_answer(200, json!({ "task": wired, "bot": bot })),
                Err(error) => failed(error),
            };
        }

        let mut patch = Obj::new();
        if let Some(pid) = body.get("projectId") {
            if pid.is_null() {
                patch.insert("projectId".into(), undefined());
            } else if let Some(pid_str) = pid.as_str()
                && store.project(bot_id, pid_str).is_some()
            {
                patch.insert("projectId".into(), json!(pid_str));
            } else {
                return refuse(
                    400,
                    "projectId must belong to this bot, or null to ungroup the thread",
                );
            }
        }
        if let Some(title) = body.get("title") {
            if !title.is_string() {
                return refuse(400, "title must be a string");
            }
            patch.insert("title".into(), title.clone());
        }
        if let Some(at) = body.get("archivedAt") {
            match at {
                Value::Null => patch.insert("archivedAt".into(), undefined()),
                at if is_timestamp(at) => patch.insert("archivedAt".into(), at.clone()),
                _ => {
                    return refuse(400, "archivedAt must be a timestamp, or null to unarchive");
                }
            };
        }
        if let Some(pinned) = body.get("pinned") {
            let Some(pinned) = pinned.as_bool() else {
                return refuse(400, "pinned must be a boolean");
            };
            patch.insert(
                "pinned".into(),
                if pinned {
                    Value::Bool(true)
                } else {
                    undefined()
                },
            );
        }
        if let Some(until) = body.get("snoozedUntil") {
            match until {
                Value::Null => patch.insert("snoozedUntil".into(), undefined()),
                until if is_timestamp(until) => patch.insert("snoozedUntil".into(), until.clone()),
                _ => {
                    return refuse(
                        400,
                        "snoozedUntil must be a timestamp, 0 to snooze until activity, or null to wake now",
                    );
                }
            };
        }
        if let Some(link) = body.get("link") {
            let link = match link {
                Value::Null => None,
                Value::String(address) => match words::thread_link_url(address) {
                    words::ThreadLink::Url(href) => Some(href),
                    words::ThreadLink::Refused => {
                        return refuse(
                            400,
                            "link must be an http(s) address of at most 2048 characters, or null to remove it",
                        );
                    }
                    words::ThreadLink::NotPorted => {
                        return Answer::NotPorted(
                            "a thread link that is not plain ASCII (the original's URL parser decides how it is written)"
                                .to_owned(),
                        );
                    }
                },
                _ => {
                    return refuse(
                        400,
                        "link must be an http(s) address of at most 2048 characters, or null to remove it",
                    );
                }
            };
            // A link a person removed is never suggested again.
            patch.insert(
                "linkAuto".into(),
                if link.is_some() {
                    undefined()
                } else {
                    Value::Bool(false)
                },
            );
            patch.insert("link".into(), link.map_or_else(undefined, Value::String));
        }
        if let Some(surface) = body.get("surface") {
            if store.thread_busy(bot_id, thread_id) {
                return refuse(
                    409,
                    "Stop this thread before changing its computer destination.",
                );
            }
            if surface.is_null() {
                patch.insert("surface".into(), undefined());
                patch.insert("surfaceSource".into(), undefined());
            } else if let Some(parsed) = surface.as_str().and_then(parse_surface) {
                patch.insert("surface".into(), json!(parsed.as_str()));
                patch.insert("surfaceSource".into(), json!("user"));
            } else {
                return refuse(
                    400,
                    "surface must be cloud, vm, local, browser, or null to follow the bot",
                );
            }
        }
        if let Some(pinned) = body.get("pinnedMessageId") {
            let known = match pinned.as_str() {
                Some(id) if !id.is_empty() => match store.messages_for(thread_id) {
                    Ok(messages) => messages
                        .iter()
                        .any(|message| get_str(message, "id") == Some(id)),
                    Err(error) => return failed(error),
                },
                _ => false,
            };
            match pinned {
                Value::Null => patch.insert("pinnedMessageId".into(), undefined()),
                Value::String(id) if id.is_empty() => {
                    patch.insert("pinnedMessageId".into(), undefined())
                }
                Value::String(id) if known => patch.insert("pinnedMessageId".into(), json!(id)),
                _ => return refuse(400, "pinnedMessageId must belong to this thread"),
            };
        }
        let mut next_selection: Option<Obj> = None;
        if let Some(raw_sel) = body.get("modelSelection") {
            if get(&current, "approvalGrant").is_some() {
                return refuse(409, "the bot's approval mode is still being confirmed");
            }
            let cur_sel = current.get("modelSelection").and_then(Value::as_object);
            let ctx = cur_sel.map(|s| (s, store.thread_busy(bot_id, thread_id)));
            match checked_model_selection(self, raw_sel, ctx, require_available_model) {
                ModelCheckResult::Ok(sel) => {
                    patch.insert("modelSelection".into(), Value::Object(sel.clone()));
                    next_selection = Some(sel);
                }
                ModelCheckResult::Refuse(answer) => return answer,
                ModelCheckResult::NotPorted(reason) => return Answer::NotPorted(reason),
            }
        }
        if body.contains_key("approvalMode") || body.contains_key("autoApprove") {
            if let Some(aa) = body.get("autoApprove")
                && !aa.is_boolean()
            {
                return refuse(400, "autoApprove must be a boolean");
            }
            let mode = match body.get("approvalMode") {
                Some(raw) => match parse_task_approval_mode(raw) {
                    Some(m) => m,
                    None => {
                        return refuse(
                            400,
                            "approvalMode must be ask, edits, auto, full, or custom",
                        );
                    }
                },
                None => {
                    if body.get("autoApprove") == Some(&Value::Bool(true)) {
                        "auto"
                    } else {
                        "ask"
                    }
                }
            };
            if mode == "custom" {
                return refuse(403, "Custom access requires trusted desktop confirmation");
            }
            let cur_mode_val = approval_mode_for(&current);
            let cur_mode = cur_mode_val.as_str().unwrap_or("ask");
            if cur_mode == "custom" {
                return refuse(
                    403,
                    "Leaving Custom approval requires confirmation in the packaged desktop app",
                );
            }
            let check_sel = next_selection
                .as_ref()
                .or_else(|| current.get("modelSelection").and_then(Value::as_object));
            if let Some(sel) = check_sel {
                match supports_approval_mode_for_engine(self, sel, mode) {
                    Some(true) => {}
                    Some(false) => {
                        return refuse(
                            400,
                            "This provider does not support the selected approval level",
                        );
                    }
                    None => {
                        return Answer::NotPorted(
                            "checking approval-mode support for non-claudeAgent engine".to_owned(),
                        );
                    }
                }
            }
            if get(&current, "approvalGrant").is_some() {
                return refuse(409, "the bot's approval mode is still being confirmed");
            }
            if mode == "auto"
                && cur_mode != "auto"
                && !is_paired_session
                && !self.desktop_managed
                && !has_origin
                && store.bots.iter().any(|b| truthy(get(b, "busy")))
            {
                return refuse(
                    409,
                    "Change approval mode from the app or a paired device while bots are working.",
                );
            }
            if mode == "auto"
                && get_str(&current, "computer") == Some("local")
                && cur_mode != "auto"
                && body.get("acknowledgeLocalAuto") != Some(&Value::Bool(true))
            {
                return refuse(
                    400,
                    "Auto mode on this computer requires confirming the warning first (acknowledgeLocalAuto)",
                );
            }
            patch.insert("approvalMode".into(), json!(mode));
            patch.insert("autoApprove".into(), Value::Bool(mode == "auto"));
        }
        if let Some(sel) = &next_selection {
            // `checkedTaskModelSwitch` (`server/index.ts:2614-2644`).
            let mut effective_current = current.clone();
            if let Some(mode) = patch.get("approvalMode") {
                effective_current.insert("approvalMode".into(), mode.clone());
            }
            if let Some(auto) = patch.get("autoApprove") {
                effective_current.insert("autoApprove".into(), auto.clone());
            }
            let profile = store.bot(bot_id).cloned();
            let mut targets = vec![effective_current];
            if update_bot_default && let Some(p) = profile {
                targets.push(p);
            }
            for target in &targets {
                let mode_val = approval_mode_for(target);
                let mode_str = mode_val.as_str().unwrap_or("ask");
                if reset_approval_to_ask && mode_str == "custom" {
                    return refuse(
                        403,
                        "Leaving Custom approval requires confirmation in the packaged desktop app",
                    );
                }
                // `sel` is guaranteed to be a configured `claudeAgent`; check whether `target`
                // is on a different driver (not configured `claudeAgent`).
                let target_inst = target
                    .get("modelSelection")
                    .and_then(|m| m.get("instanceId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !self.engines.contains_key(target_inst) {
                    return Answer::NotPorted(format!(
                        "switching model away from non-claudeAgent instance \"{target_inst}\" (requires F15 ProviderRegistry)"
                    ));
                }
            }
            if reset_approval_to_ask && store.thread_busy(bot_id, thread_id) {
                return refuse(
                    409,
                    "Stop work in the selected scope before switching its permissions",
                );
            }
            match store.switch_task_model(
                bot_id,
                thread_id,
                sel,
                update_bot_default,
                reset_approval_to_ask,
                &patch,
            ) {
                Ok(Some(task)) => {
                    let wired = store.wire_task_of(bot_id, &task);
                    let visible = VisibleSet::new(&store.bots, viewer.clone());
                    return match store.public_bot_for(bot_id, &visible) {
                        Ok(bot) => json_answer(200, json!({ "task": wired, "bot": bot })),
                        Err(error) => failed(error),
                    };
                }
                Ok(None) => return refuse(404, "no such task"),
                Err(error) => return failed(error),
            }
        }
        if let Err(error) = store.patch_task(bot_id, thread_id, &patch) {
            return failed(error);
        }
        let Some(task) = store.task_by_thread(bot_id, thread_id).cloned() else {
            return refuse(404, "no such task");
        };
        let wired = store.wire_task_of(bot_id, &task);
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        match store.public_bot_for(bot_id, &visible) {
            Ok(bot) => json_answer(200, json!({ "task": wired, "bot": bot })),
            Err(error) => failed(error),
        }
    }

    /// `POST /api/bots/{id}/tasks/{thread}`: navigation only.
    fn open_task(
        &self,
        bot_id: &str,
        thread_id: &str,
        query: &str,
        viewer: &Viewer,
        is_admin: bool,
    ) -> Answer {
        let mut store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let asked = param(query, "messages");
        let limit = match Self::page_limit(query, "messages") {
            Ok(limit) => limit,
            Err(answer) => return answer,
        };
        match store.switch_task(bot_id, thread_id) {
            Ok(true) => {}
            Ok(false) => return refuse(404, "no such task"),
            Err(error) => return failed(error),
        }
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        if let Err(error) = store.read_thread_notifications_for(thread_id, &visible, is_admin) {
            return failed(error);
        }
        let Some(bot) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        let mut wired = store.wire_bot(&bot, None);
        if !wired.contains_key("tasks") {
            wired.insert("tasks".into(), json!([]));
        }
        if asked.as_deref() != Some("0") {
            match store.message_page(thread_id, limit) {
                Ok(page) => crate::js::assign(&mut wired, &crate::wire::page_wire(&page)),
                Err(error) => return failed(error),
            }
        }
        let shown = visible.member_bot(clean_bot_obj(&wired));
        json_answer(200, json!({ "bot": Value::Object(shown) }))
    }

    /// `DELETE /api/bots/{id}/tasks/{thread}`.
    fn delete_task(&self, bot_id: &str, thread_id: &str, viewer: &Viewer) -> Answer {
        let mut store = self.store();
        if store.task_by_thread(bot_id, thread_id).is_none() {
            return refuse(404, "no such task");
        }
        if store.thread_busy(bot_id, thread_id) {
            return refuse(409, "this task is running — stop it first");
        }
        match store.delete_tasks(bot_id, &[thread_id.to_owned()]) {
            Ok(Some(result)) if !result.deleted.is_empty() => {}
            Ok(_) => return refuse(404, "no such task"),
            Err(error) => return failed(error),
        }
        self.clear_queued_for_thread(thread_id);
        let _ = close_open_approvals(self, &mut store, thread_id);
        self.revoke_internal_capabilities_for_thread(thread_id);
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        match store.public_bot_for(bot_id, &visible) {
            Ok(bot) => json_answer(200, json!({ "bot": bot })),
            Err(error) => failed(error),
        }
    }

    /// `POST /api/bots/{id}/tasks` (`server/routes/tasks.ts:184-223`).
    fn create_task(
        &self,
        bot_id: &str,
        body: BodySlice<'_>,
        viewer: &Viewer,
        is_paired_session: bool,
        is_admin: bool,
        actor_key: Option<&str>,
    ) -> Answer {
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Some(body) = body.as_object() else {
            return refuse(400, "body must be a JSON object");
        };
        if body
            .get("select")
            .is_some_and(|select| !select.is_boolean())
        {
            return refuse(400, "select must be a boolean");
        }
        let mut store = self.store();
        let Some(bot) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        let cwd: Option<String> = if let Some(raw_cwd) = body.get("cwd") {
            if !is_admin {
                return refuse(403, "Choosing a working folder requires the admin scope");
            }
            match validate_bot_cwd(raw_cwd) {
                Ok(Some(valid)) => Some(valid),
                Ok(None) => {
                    return refuse(
                        400,
                        "Choose an existing working folder, or omit cwd to use the bot's default",
                    );
                }
                Err(error) => return refuse(400, &error),
            }
        } else {
            None
        };
        let approval_mode: Option<&str> = match body.get("approvalMode") {
            None => None,
            Some(Value::String(s)) if s == "ask" => Some("ask"),
            Some(Value::String(s)) if s == "full" => {
                // On a personal server `sharedWorkspaceFullAccessEnabled()` is always false.
                return refuse(
                    403,
                    "New Full tasks require the operator's dedicated shared-workspace policy",
                );
            }
            Some(_) => return refuse(400, "new task approvalMode must be ask or full"),
        };
        let project_id: Option<&str> = match body.get("projectId") {
            None => None,
            Some(Value::String(pid)) if store.project(bot_id, pid).is_some() => Some(pid.as_str()),
            Some(_) => return refuse(400, "projectId must belong to this bot"),
        };
        let _ = bot;
        let title = body.get("title").and_then(Value::as_str);
        let select = body.get("select") != Some(&Value::Bool(false));
        let starter = is_paired_session.then_some(actor_key).flatten();
        match store.create_task_full(
            bot_id,
            title,
            select,
            project_id,
            None,
            approval_mode,
            cwd.as_deref(),
            starter,
        ) {
            Ok(Some(task)) => {
                let visible = VisibleSet::new(&store.bots, viewer.clone());
                self.task_response(&mut store, bot_id, &task, 201, &visible)
            }
            Ok(None) => refuse(500, "couldn't create that task"),
            Err(error) => failed(error),
        }
    }

    /// `{ bot: memberBot(publicBot(bot), visible), task: wireTask(task, bot.modelSelection) }`.
    fn task_response(
        &self,
        store: &mut crate::store::Store,
        bot_id: &str,
        task: &Obj,
        status: u16,
        visible: &VisibleSet,
    ) -> Answer {
        let wired = store.wire_task_of(bot_id, task);
        match store.public_bot_for(bot_id, visible) {
            Ok(bot) => json_answer(status, json!({ "bot": bot, "task": wired })),
            Err(error) => failed(error),
        }
    }

    fn fork_task(
        &self,
        bot_id: &str,
        thread_id: &str,
        body: BodySlice<'_>,
        viewer: &Viewer,
        actor_key: Option<&str>,
    ) -> Answer {
        let mut store = self.store();
        if store.task_by_thread(bot_id, thread_id).is_none() {
            return refuse(404, "no such conversation");
        }
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let message_id = body
            .as_object()
            .filter(|body| body.keys().all(|key| key == "messageId"))
            .and_then(|body| body.get("messageId"))
            .and_then(Value::as_str);
        let Some(message_id) = message_id else {
            return refuse(400, "messageId must be a string");
        };
        if store.thread_busy(bot_id, thread_id) {
            return refuse(409, "this conversation is running — wait for it to finish");
        }
        match store.fork_task(bot_id, thread_id, message_id) {
            Ok(Some(task)) => {
                if let Some(person) = actor_key
                    && let Some(new_thread_id) = get_str(&task, "threadId")
                {
                    store.record_thread_starter(new_thread_id, person);
                }
                let visible = VisibleSet::new(&store.bots, viewer.clone());
                self.task_response(&mut store, bot_id, &task, 201, &visible)
            }
            Ok(None) => refuse(404, "no such completed message in this conversation"),
            Err(error) => failed(error),
        }
    }

    fn delete_tasks(&self, bot_id: &str, body: BodySlice<'_>, viewer: &Viewer) -> Answer {
        let body = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let thread_ids = match bulk_delete_thread_ids(&body) {
            Ok(thread_ids) => thread_ids,
            Err(error) => return refuse(400, &error),
        };
        let mut store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let mut allowed = Vec::new();
        let mut refused = Vec::new();
        for thread_id in thread_ids {
            if store.task_by_thread(bot_id, &thread_id).is_none() {
                refused.push(json!({ "threadId": thread_id, "reason": "not-found" }));
            } else if store.thread_busy(bot_id, &thread_id) {
                refused.push(json!({ "threadId": thread_id, "reason": "busy" }));
            } else {
                allowed.push(thread_id);
            }
        }
        let result = match store.delete_tasks(bot_id, &allowed) {
            Ok(Some(result)) => result,
            Ok(None) => return refuse(404, NO_SUCH_BOT),
            Err(error) => return failed(error),
        };
        for thread_id in &result.deleted {
            self.clear_queued_for_thread(thread_id);
            let _ = close_open_approvals(self, &mut store, thread_id);
            self.revoke_internal_capabilities_for_thread(thread_id);
        }
        for thread_id in &result.missing {
            refused.push(json!({ "threadId": thread_id, "reason": "not-found" }));
        }
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        match store.public_bot_for(bot_id, &visible) {
            Ok(bot) => json_answer(
                200,
                json!({ "bot": bot, "deleted": result.deleted, "refused": refused }),
            ),
            Err(error) => failed(error),
        }
    }

    /// `PATCH /api/bots/{id}/projects/order` (`server/routes/tasks.ts:124-137`).
    fn reorder_projects(&self, bot_id: &str, body: BodySlice<'_>, viewer: &Viewer) -> Answer {
        let mut store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let body = match read_body(body) {
            Ok(value) => value,
            Err(answer) => return answer,
        };
        let ids: Option<Vec<String>> = body
            .as_object()
            .filter(|obj| obj.keys().all(|k| k == "projectIds"))
            .and_then(|obj| obj.get("projectIds"))
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect()
            });
        let Some(ids) = ids else {
            return refuse(400, "projectIds must be an array of folder IDs");
        };
        let projects = match store.reorder_projects(bot_id, &ids) {
            Ok(Some(projects)) => projects,
            Ok(None) => {
                return refuse(
                    400,
                    "projectIds must include each of this bot's folders exactly once",
                );
            }
            Err(error) => return failed(error),
        };
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        match store.public_bot_for(bot_id, &visible) {
            Ok(bot) => json_answer(200, json!({ "projects": projects, "bot": bot })),
            Err(error) => failed(error),
        }
    }

    /// `POST /api/bots/{id}/projects` and `PATCH /api/bots/{id}/projects/{projectId}`
    /// (`server/routes/tasks.ts:138-166`).
    fn save_project(
        &self,
        bot_id: &str,
        project_id: Option<&str>,
        body: BodySlice<'_>,
        viewer: &Viewer,
    ) -> Answer {
        let mut store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        if let Some(pid) = project_id
            && store.project(bot_id, pid).is_none()
        {
            return refuse(404, "no such folder");
        }
        let body = match read_body(body) {
            Ok(value) => value,
            Err(answer) => return answer,
        };
        let Some(obj) = body.as_object() else {
            return refuse(400, "body must be a JSON object");
        };
        if obj.keys().any(|key| key != "name" && key != "emoji") {
            return refuse(400, "unsupported folder setting");
        }
        let creating = project_id.is_none();
        let name = if creating || obj.contains_key("name") {
            let Some(raw) = obj.get("name").and_then(Value::as_str) else {
                return refuse(400, "folder name must be between 1 and 80 characters");
            };
            let trimmed = trim(raw);
            if trimmed.is_empty() || utf16_len(trimmed) > 80 {
                return refuse(400, "folder name must be between 1 and 80 characters");
            }
            Some(trimmed)
        } else {
            None
        };
        let emoji: Option<Option<&str>> = match obj.get("emoji") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) if is_project_emoji(s) => Some(Some(s.as_str())),
            Some(_) => {
                return refuse(400, "folder emoji must be one emoji, or null to reset it");
            }
        };
        let project = if let Some(pid) = project_id {
            match store.patch_project(bot_id, pid, name, emoji) {
                Ok(Some(project)) => project,
                Ok(None) => return refuse(404, "no such folder"),
                Err(error) => return failed(error),
            }
        } else {
            match store.create_project(bot_id, name.unwrap_or(""), emoji.flatten()) {
                Ok(Some(project)) => project,
                Ok(None) => return refuse(404, NO_SUCH_BOT),
                Err(error) => return failed(error),
            }
        };
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        match store.public_bot_for(bot_id, &visible) {
            Ok(bot) => json_answer(
                if creating { 201 } else { 200 },
                json!({ "project": Value::Object(project), "bot": bot }),
            ),
            Err(error) => failed(error),
        }
    }

    /// `DELETE /api/bots/{id}/projects/{projectId}` (`server/routes/tasks.ts:138-146`).
    fn delete_project(&self, bot_id: &str, project_id: &str, viewer: &Viewer) -> Answer {
        let mut store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        match store.delete_project(bot_id, project_id) {
            Ok(false) => return refuse(404, "no such folder"),
            Ok(true) => {}
            Err(error) => return failed(error),
        }
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        match store.public_bot_for(bot_id, &visible) {
            Ok(bot) => json_answer(200, json!({ "bot": bot })),
            Err(error) => failed(error),
        }
    }

    /// `POST /api/bots/{id}/tasks/{thread}/title` (`server/routes/tasks.ts:425-447`).
    fn regenerate_task_title(&self, bot_id: &str, thread_id: &str) -> Answer {
        let mut store = self.store();
        let Some(current) = store.project_bot_for_task(bot_id, thread_id) else {
            return refuse(404, "no such task");
        };
        let instance_id = current
            .get("modelSelection")
            .and_then(Value::as_object)
            .and_then(|s| get_str(s, "instanceId"))
            .unwrap_or("");
        if instance_id != "claude" {
            return refuse(
                409,
                "this bot's model can't generate a title — rename the thread instead",
            );
        }
        let tail = match store.messages_tail(thread_id, 200) {
            Ok(page) => page,
            Err(error) => return failed(error),
        };
        let has_excerpt = tail.messages.iter().any(|m| {
            get_str(m, "kind") == Some("text")
                && !truthy(m.get("aside"))
                && !truthy(m.get("queued"))
                && get_str(m, "text").is_some_and(|t| !trim(t).is_empty())
        });
        if !has_excerpt {
            return refuse(409, "this thread has no messages to take a title from yet");
        }
        Answer::NotPorted(
            "generating a thread title with the AI engine (POST /api/bots/{id}/tasks/{thread}/title) is not ported"
                .to_owned(),
        )
    }
}
