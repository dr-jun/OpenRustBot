//! Sidebar section (department) routes (`server/routes/sidebar-sections.ts`, feature F04 / K201):
//!
//! - `GET /api/sidebar-sections`
//! - `POST /api/sidebar-sections`
//! - `PATCH /api/sidebar-sections?section=...`
//! - `PUT /api/sidebar-sections?section=...`
//! - `DELETE /api/sidebar-sections?section=...`

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::js::{clean_bot_obj, trim, utf16_len};
use crate::section_context::SectionContextError;
use crate::store::{SetBotsSectionRefusal, UpdateTeamMembersRefusal};
use crate::turn::App;
use crate::visibility::VisibleSet;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, failed, is_id, json_answer, param, read_body, refuse};

/// `MAX_WORKSPACE_BOTS`.
const MAX_WORKSPACE_BOTS: usize = 100;

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/sidebar-sections",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("sidebar-sections")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.get_sidebar_sections()),
    },
    RouteSpec {
        label: "POST /api/sidebar-sections",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("sidebar-sections")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.post_sidebar_sections(req)),
    },
    RouteSpec {
        label: "PATCH /api/sidebar-sections",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("sidebar-sections")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.patch_or_delete_sidebar_section(req, false)),
    },
    RouteSpec {
        label: "PUT /api/sidebar-sections",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("sidebar-sections")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.put_sidebar_sections(req)),
    },
    RouteSpec {
        label: "DELETE /api/sidebar-sections",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("sidebar-sections")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.patch_or_delete_sidebar_section(req, true)),
    },
];

/// Exact `userError(key)` payload (`server/user-errors.ts`).
fn user_error_answer(status: u16, key: &'static str, error: &'static str) -> Answer {
    json_answer(status, json!({ "error": error, "errorKey": key }))
}

/// `storeRefusal(error)` (`server/routes/sidebar-sections.ts:9-15`).
fn store_refusal_answer(error: &'static str) -> Answer {
    let status = if error == "No such department" {
        404
    } else {
        409
    };
    let key = match error {
        "No such department" => Some("serverError.department.notFound"),
        "Department name must be 1 to 60 characters without control characters" => {
            Some("serverError.department.nameRule")
        }
        "A department with that name already exists" => Some("serverError.department.duplicate"),
        "Stop this department's active work before renaming it" => {
            Some("serverError.department.renameBusy")
        }
        "Move all bots (including archived bots) and group chats out of this department first" => {
            Some("serverError.department.emptyFirst")
        }
        "Stop this department's active work before deleting it" => {
            Some("serverError.department.deleteBusy")
        }
        "General already has a Chief of Staff. Move or change this department's Chief before deleting it" => {
            Some("serverError.department.generalChief")
        }
        _ => None,
    };
    match key {
        Some(key) => user_error_answer(status, key, error),
        None => refuse(status, error),
    }
}

fn section_context_error_answer(error: SectionContextError) -> Answer {
    match error.user_error_key() {
        Some(key) => json_answer(500, json!({ "error": error.message(), "errorKey": key })),
        None => failed(error.message()),
    }
}

fn parse_bot_id_array(value: &Value) -> Option<Vec<String>> {
    let items = value.as_array()?;
    if items.len() > MAX_WORKSPACE_BOTS {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let id = item.as_str()?;
        if !is_id(id) {
            return None;
        }
        out.push(id.to_owned());
    }
    Some(out)
}

/// Returns true if `<dataDir>/team-computers.json` exists and holds any computer assigned to a
/// non-null section (or is unreadable). When absent or empty, `teamComputers` has no entries.
fn has_team_computer_for_section(data_dir: &std::path::Path, section: Option<&str>) -> bool {
    let path = data_dir.join("team-computers.json");
    if !path.exists() {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return true;
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) else {
        return true;
    };
    let Some(Value::Array(computers)) = root.get("computers") else {
        return true;
    };
    computers.iter().any(|entry| {
        let assigned = entry.get("section").and_then(Value::as_str);
        match section {
            Some(target) => assigned == Some(target),
            None => assigned.is_some(),
        }
    })
}

impl App {
    fn get_sidebar_sections(&self) -> Answer {
        let sections = self.store().sections();
        json_answer(200, json!({ "sections": sections }))
    }

    fn patch_or_delete_sidebar_section(&self, request: Incoming<'_>, is_delete: bool) -> Answer {
        let section = param(request.query, "section")
            .map(|s| trim(&s).to_owned())
            .filter(|s| !s.is_empty());
        let Some(section) = section else {
            return refuse(400, "Choose a named department");
        };
        if is_delete && has_team_computer_for_section(self.data_dir(), Some(&section)) {
            return user_error_answer(
                409,
                "serverError.department.unassignComputer",
                "Unassign this department's computer before deleting the department",
            );
        }
        let next_name = if is_delete {
            None
        } else {
            let body = match read_body(request.body_slice()) {
                Ok(body) => body,
                Err(answer) => return answer,
            };
            let parsed = body.as_object().and_then(|map| {
                if map.len() != 1 {
                    return None;
                }
                let raw = map.get("name")?.as_str()?;
                let trimmed = trim(raw);
                let len = utf16_len(trimmed);
                (1..=60).contains(&len).then(|| trimmed.to_owned())
            });
            let Some(name) = parsed else {
                return user_error_answer(
                    400,
                    "serverError.department.nameLength",
                    "Department name must be 1 to 60 characters",
                );
            };
            if has_team_computer_for_section(self.data_dir(), Some(&section))
                || has_team_computer_for_section(self.data_dir(), Some(&name))
            {
                return Answer::NotPorted(
                    "renaming a department with a team computer assigned".to_owned(),
                );
            }
            Some(name)
        };
        let mut store = self.store();
        let outcome = match next_name.as_deref() {
            None => store.delete_section(&section),
            Some(next) => store.rename_section(&section, next),
        };
        match outcome {
            Ok(Some(err)) => store_refusal_answer(err),
            Ok(None) => {
                match next_name.as_deref() {
                    None => self.forget_paused_department(&store, &section),
                    Some(next) => self.rename_paused_department(&store, &section, next),
                }
                json_answer(200, json!({ "sections": store.sections() }))
            }
            Err(err) => section_context_error_answer(err),
        }
    }

    fn put_sidebar_sections(&self, request: Incoming<'_>) -> Answer {
        let section = param(request.query, "section")
            .map(|s| trim(&s).to_owned())
            .filter(|s| !s.is_empty());
        {
            let store = self.store();
            let exists = section
                .as_deref()
                .is_some_and(|s| store.sections().iter().any(|existing| existing == s));
            if !exists {
                return user_error_answer(
                    404,
                    "serverError.department.notFound",
                    "No such department",
                );
            }
        }
        let section = section.unwrap_or_default();
        let body = match read_body(request.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let parsed = body.as_object().and_then(|map| {
            if map.len() != 2 {
                return None;
            }
            let add_bot_ids = parse_bot_id_array(map.get("addBotIds")?)?;
            let remove_bot_ids = parse_bot_id_array(map.get("removeBotIds")?)?;
            Some((add_bot_ids, remove_bot_ids))
        });
        let Some((add_bot_ids, remove_bot_ids)) = parsed else {
            return refuse(400, "Provide addBotIds and removeBotIds");
        };
        if has_team_computer_for_section(self.data_dir(), None) {
            return Answer::NotPorted(
                "moving bots across departments with team computers assigned".to_owned(),
            );
        }
        let mut store = self.store();
        let result = match store.update_team_members(&section, &add_bot_ids, &remove_bot_ids) {
            Ok(result) => result,
            Err(err) => return section_context_error_answer(err),
        };
        match result {
            Ok(bots) => {
                let visible = VisibleSet::new(&store.bots, request.viewer.clone());
                let wired: Vec<Value> = bots
                    .iter()
                    .map(|bot| {
                        // Exact parity with `result.bots.map(wireBot)` (`sidebar-sections.ts:70`,
                        // `server/index.ts:2865`): `Array.prototype.map` passes the numeric index
                        // as `onlyThreadId`, which is `!== undefined` and matches no string
                        // `task.threadId`, yielding `tasks: []` whenever `bot.tasks` is present.
                        Value::Object(
                            visible.member_bot(clean_bot_obj(&store.wire_bot(bot, Some("\0")))),
                        )
                    })
                    .collect();
                json_answer(200, json!({ "sections": store.sections(), "bots": wired }))
            }
            Err(UpdateTeamMembersRefusal::ChiefConflict) => user_error_answer(
                409,
                "serverError.department.moveChiefConflict",
                "A department can have only one Chief of Staff. Change the Chief before moving this bot.",
            ),
            Err(UpdateTeamMembersRefusal::MembershipChanged) => user_error_answer(
                409,
                "serverError.department.membershipChanged",
                "Department membership changed. Reopen the dialog and try again.",
            ),
            Err(UpdateTeamMembersRefusal::Unavailable) => {
                refuse(404, "One or more bots are unavailable")
            }
        }
    }

    fn post_sidebar_sections(&self, request: Incoming<'_>) -> Answer {
        let body = match read_body(request.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let parsed = body.as_object().and_then(|map| {
            if map.keys().any(|k| k != "name" && k != "botIds") {
                return None;
            }
            let name = map.get("name")?.as_str()?.to_owned();
            let bot_ids = match map.get("botIds") {
                None => Vec::new(),
                Some(val) => parse_bot_id_array(val)?,
            };
            Some((name, bot_ids))
        });
        let Some((raw_name, raw_bot_ids)) = parsed else {
            return refuse(400, "Provide a department name and up to 100 valid botIds");
        };
        let name = trim(&raw_name).to_owned();
        if utf16_len(&name) > 60 {
            return refuse(400, "name must be at most 60 characters");
        }
        let mut bot_ids = Vec::new();
        let mut seen = HashSet::new();
        for id in raw_bot_ids {
            if seen.insert(id.clone()) {
                bot_ids.push(id);
            }
        }
        if name.is_empty() && bot_ids.is_empty() {
            return refuse(400, "Department name is required");
        }
        if !bot_ids.is_empty() && has_team_computer_for_section(self.data_dir(), None) {
            return Answer::NotPorted(
                "moving bots across departments with team computers assigned".to_owned(),
            );
        }
        let mut store = self.store();
        let result = match store.set_bots_section(&bot_ids, &name) {
            Ok(result) => result,
            Err(err) => return section_context_error_answer(err),
        };
        match result {
            Ok(bots) => {
                let visible = VisibleSet::new(&store.bots, request.viewer.clone());
                let wired: Vec<Value> = bots
                    .iter()
                    .map(|bot| {
                        // Exact parity with `result.bots.map(wireBot)` (`sidebar-sections.ts:70`,
                        // `server/index.ts:2865`): `Array.prototype.map` passes the numeric index
                        // as `onlyThreadId`, which is `!== undefined` and matches no string
                        // `task.threadId`, yielding `tasks: []` whenever `bot.tasks` is present.
                        Value::Object(
                            visible.member_bot(clean_bot_obj(&store.wire_bot(bot, Some("\0")))),
                        )
                    })
                    .collect();
                json_answer(
                    200,
                    json!({
                        "section": name,
                        "sections": store.sections(),
                        "bots": wired,
                    }),
                )
            }
            Err(SetBotsSectionRefusal::ChiefConflict) => user_error_answer(
                409,
                "serverError.department.oneChief",
                "A department can have only one Chief of Staff. Choose one Chief or use a department without one.",
            ),
            Err(SetBotsSectionRefusal::Unavailable) => {
                refuse(404, "one or more bots are unavailable")
            }
        }
    }
}
