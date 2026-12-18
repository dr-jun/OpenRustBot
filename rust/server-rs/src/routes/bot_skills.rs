//! Per-bot skills & skills-library routes (`server/routes/bot-skills.ts`, K160):
//! - `POST /api/bots/{id}/skill-template`
//! - `GET/POST /api/bots/{id}/skills`
//! - `GET/PATCH/DELETE /api/bots/{id}/skills/{slug}`
//! - `POST /api/bots/{id}/skills/{slug}/share`
//! - `POST /api/threads/{id}/share-skill`
//! - `GET/POST /api/skills-library`
//! - `GET/PATCH /api/skills-library/{slug}`
//! - `PUT /api/bots/{id}/skills-library`
//!
//! Not ported (`501`, before mutating state):
//! - Sharing a learned skill into the skills library when `shareLearnedSkills` is enabled
//!   (`POST /api/bots/{id}/skills/{slug}/share` and `POST /api/threads/{id}/share-skill`).

use std::collections::HashSet;
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::js::{Obj, get, get_str, obj, utf16_len};
use crate::memory_upkeep::text::locale_compare;
use crate::skills::{
    NativeSkill, UnassignResult, discover_native_skills, imported_skill_listings,
    install_library_skill, install_skill, is_native_skill_enabled, library_skill_opt_outs,
    library_skills_for_bot, list_bot_skills_with_origin, list_library_skills, list_skills,
    list_staged_skill_listings, native_skill_listing_obj, parse_skill_md, read_imported_skill_file,
    read_imported_skills, read_library_skill_file, read_native_skill_file, read_skill_file,
    read_skill_library_index, remove_skill, set_imported_skill_enabled,
    set_library_skill_every_bot, set_library_skill_opt_out, set_library_skill_review_state,
    set_native_skill_enabled, set_skill_enabled, unassign_library_skill,
    validate_bot_skill_template,
};
use crate::store::Store;
use crate::turn::App;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, BodySlice, NO_SUCH_BOT, failed, json_answer, param, read_body, refuse};

const SKILLS_LIBRARY_DISABLED: &str = "skills library is not enabled";
const SHARE_LEARNED_SKILLS_DISABLED: &str = "sharing learned skills is not enabled";
const NO_SUCH_SKILL: &str = "no such skill";

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "POST /api/bots/{id}/skill-template",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("skill-template")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.post_skill_template(params[0], req.body_slice())
        }),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/skills",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("skills")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.get_bot_skills(params[0], req.query)),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/skills",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("skills")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.post_bot_skills(params[0], req.body_slice())
        }),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/skills/{slug}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("skills"), Seg::Slug]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, params| {
            app.get_bot_skill_file(params[0], params[1])
        }),
    },
    RouteSpec {
        label: "PATCH /api/bots/{id}/skills/{slug}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("skills"), Seg::Slug]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.patch_bot_skill(params[0], params[1], req.body_slice())
        }),
    },
    RouteSpec {
        label: "DELETE /api/bots/{id}/skills/{slug}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("skills"), Seg::Slug]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, params| app.delete_bot_skill(params[0], params[1])),
    },
    RouteSpec {
        label: "GET /api/skills-library",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("skills-library")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, _params| app.get_skills_library()),
    },
    RouteSpec {
        label: "POST /api/skills-library",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("skills-library")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _params| app.post_skills_library(req.body_slice())),
    },
    RouteSpec {
        label: "GET /api/skills-library/{slug}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("skills-library"), Seg::Slug]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, params| app.get_skills_library_file(params[0])),
    },
    RouteSpec {
        label: "PATCH /api/skills-library/{slug}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("skills-library"), Seg::Slug]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.patch_skills_library(params[0], req.body_slice())
        }),
    },
    RouteSpec {
        label: "PUT /api/bots/{id}/skills-library",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("skills-library")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.put_bot_skills_library(params[0], req.body_slice())
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/skills/{slug}/share",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("skills"),
            Seg::Slug,
            Seg::Lit("share"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, params| {
            app.post_bot_skill_share(params[0], params[1])
        }),
    },
    RouteSpec {
        label: "POST /api/threads/{id}/share-skill",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("threads"), Seg::Id, Seg::Lit("share-skill")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, params| {
            app.post_thread_share_skill(params[0], req.body_slice())
        }),
    },
];

fn bot_assigned_skills(bot: &Obj) -> Option<Vec<String>> {
    let arr = bot.get("assignedSkills")?.as_array()?;
    Some(
        arr.iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
    )
}

fn thread_folder(store: &Store, bot: &Obj, thread_id: &str) -> Option<PathBuf> {
    let bot_id = get_str(bot, "id").unwrap_or("");
    let task = store.task_by_thread(bot_id, thread_id);
    if let Some(cwd) = task.and_then(|t| get_str(t, "cwd")) {
        return Some(PathBuf::from(cwd));
    }
    if task.is_some_and(|t| {
        t.get("resumeCursors")
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty())
    }) {
        return None;
    }
    if let Some(cwd) = get_str(bot, "cwd") {
        return Some(PathBuf::from(cwd));
    }
    Some(
        store
            .data_dir
            .join("task-workspaces")
            .join(bot_id)
            .join(thread_id),
    )
}

impl App {
    fn native_skills_for(&self, store: &Store, bot: &Obj, thread_id: &str) -> Vec<NativeSkill> {
        let has_engine = get(bot, "modelSelection")
            .and_then(|m| m.get("instanceId"))
            .and_then(Value::as_str)
            .is_some_and(|id| self.engines.contains_key(id));
        if !has_engine {
            return Vec::new();
        }
        let cwd = thread_folder(store, bot, thread_id);
        discover_native_skills(
            self.claude_user_skills_enabled,
            self.env_home.as_deref(),
            cwd.as_deref(),
        )
    }

    /// Port of `skillsHost.listBotSkills(bot, threadId)` (`server/host/skills-library.ts:93-104`).
    pub(crate) fn list_bot_skills(&self, store: &Store, bot: &Obj, thread_id: &str) -> Vec<Obj> {
        let bot_id = get_str(bot, "id").unwrap_or("");
        let mut own = list_skills(&store.data_dir, bot_id);
        if self.skills_library_enabled {
            let own_names: HashSet<String> = own
                .iter()
                .filter_map(|s| get_str(s, "name").map(str::to_owned))
                .collect();
            let assigned: HashSet<String> = bot_assigned_skills(bot)
                .unwrap_or_default()
                .into_iter()
                .collect();
            own.extend(library_skills_for_bot(
                &store.data_dir,
                bot_id,
                &assigned,
                &own_names,
                false,
            ));
        }
        let mut names: HashSet<String> = own
            .iter()
            .filter_map(|s| get_str(s, "name").map(str::to_owned))
            .collect();
        let imported = imported_skill_listings(&store.data_dir, bot_id, &names);
        for item in &imported {
            if let Some(n) = get_str(item, "name") {
                names.insert(n.to_owned());
            }
        }
        let mut listed = own;
        listed.extend(imported);
        for skill in self.native_skills_for(store, bot, thread_id) {
            if names.insert(skill.name.clone()) {
                let enabled = is_native_skill_enabled(&store.data_dir, bot_id, &skill.name);
                listed.push(native_skill_listing_obj(&skill, enabled));
            }
        }
        listed
    }

    /// Port of `skillsHost.readBotSkillFile(bot, name)` (`server/host/skills-library.ts:105-115`).
    fn read_bot_skill_file(&self, store: &Store, bot: &Obj, name: &str) -> Option<String> {
        let bot_id = get_str(bot, "id").unwrap_or("");
        if let Some(own) = read_skill_file(&store.data_dir, bot_id, name) {
            return Some(own);
        }
        // Private wins collisions: a private skill that no longer verifies must not fall through.
        if list_skills(&store.data_dir, bot_id)
            .iter()
            .any(|s| get_str(s, "name") == Some(name))
        {
            return None;
        }
        if self.skills_library_enabled {
            let assigned = bot_assigned_skills(bot).unwrap_or_default();
            let opt_outs = library_skill_opt_outs(&store.data_dir, bot_id);
            let eligible = list_library_skills(&store.data_dir).iter().any(|skill| {
                get_str(skill, "name") == Some(name)
                    && (assigned.iter().any(|a| a == name)
                        || (skill.get("everyBot") == Some(&Value::Bool(true))
                            && !opt_outs.contains(name)))
            });
            if eligible {
                return read_library_skill_file(&store.data_dir, name);
            }
        }
        if read_imported_skills(&store.data_dir)
            .iter()
            .any(|(k, _)| k == name)
        {
            return read_imported_skill_file(&store.data_dir, name);
        }
        let default_thread = get_str(bot, "threadId").unwrap_or("");
        let native = self
            .native_skills_for(store, bot, default_thread)
            .into_iter()
            .find(|s| s.name == name)?;
        read_native_skill_file(&native)
    }

    fn post_skill_template(&self, bot_id: &str, body: BodySlice<'_>) -> Answer {
        let store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let parsed_body = match read_body(body) {
            Ok(v) => v,
            Err(answer) => return answer,
        };
        let input = match validate_bot_skill_template(&parsed_body) {
            Ok(i) => i,
            Err(msg) => return refuse(400, &msg),
        };
        match parse_skill_md(&input.text) {
            Ok(parsed) if parsed.name == input.name => {}
            _ => return refuse(400, "Skill name does not match its contents"),
        }
        let installed = match install_skill(&store.data_dir, bot_id, &input.source, &input.text) {
            Ok(obj) => obj,
            Err(msg) => return refuse(422, &msg),
        };
        if input.enabled
            && let Err(msg) = set_skill_enabled(&store.data_dir, bot_id, &input.name, true)
        {
            return refuse(422, &msg);
        }
        // Matches `bot-skills.ts:39-45`: returns the `installed` snapshot from `installSkill`
        // (with `enabled: false`) even when `input.enabled` switched it on right afterward.
        json_answer(201, json!({ "installed": Value::Object(installed) }))
    }

    fn get_bot_skills(&self, bot_id: &str, query: &str) -> Answer {
        let store = self.store();
        let Some(bot) = store.bot(bot_id) else {
            return refuse(404, NO_SUCH_BOT);
        };
        let default_thread = get_str(bot, "threadId").unwrap_or("");
        let thread_id = param(query, "threadId")
            .filter(|asked| store.task_by_thread(bot_id, asked).is_some())
            .unwrap_or_else(|| default_thread.to_owned());
        let staged = list_staged_skill_listings(&store.data_dir, bot_id);
        if self.skills_library_enabled {
            let assigned = bot_assigned_skills(bot);
            let (mut skills, library) =
                list_bot_skills_with_origin(&store.data_dir, bot_id, assigned.as_deref());
            let names: HashSet<String> = skills
                .iter()
                .filter_map(|s| get_str(s, "name").map(str::to_owned))
                .collect();
            for extra in self.list_bot_skills(&store, bot, &thread_id) {
                if get_str(&extra, "name").is_some_and(|n| !names.contains(n)) {
                    skills.push(extra);
                }
            }
            let mut out = Obj::new();
            out.insert(
                "skills".into(),
                Value::Array(skills.into_iter().map(Value::Object).collect()),
            );
            out.insert(
                "library".into(),
                Value::Array(library.into_iter().map(Value::Object).collect()),
            );
            if let Some(assigned_list) = assigned {
                out.insert("assignedSkills".into(), json!(assigned_list));
            }
            out.insert("staged".into(), Value::Array(staged));
            return json_answer(200, Value::Object(out));
        }
        let skills: Vec<Value> = self
            .list_bot_skills(&store, bot, &thread_id)
            .into_iter()
            .map(Value::Object)
            .collect();
        json_answer(200, json!({ "skills": skills, "staged": staged }))
    }

    fn post_bot_skills(&self, bot_id: &str, body: BodySlice<'_>) -> Answer {
        let store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let parsed = match read_body(body) {
            Ok(v) => v,
            Err(answer) => return answer,
        };
        let valid_source = parsed
            .as_object()
            .and_then(|o| o.get("source"))
            .and_then(Value::as_str)
            .is_some_and(|s| {
                let len = utf16_len(s);
                (1..=2000).contains(&len)
            });
        if !valid_source {
            return refuse(
                400,
                "source must be a GitHub or skills.sh URL, or owner/repo",
            );
        }
        Answer::NotPorted(
            "POST /api/bots/{id}/skills remote skill fetch (fetchSkillFromSource)".to_owned(),
        )
    }

    fn get_bot_skill_file(&self, bot_id: &str, slug: &str) -> Answer {
        let store = self.store();
        let text = store
            .bot(bot_id)
            .and_then(|bot| self.read_bot_skill_file(&store, bot, slug));
        match text {
            Some(text) => json_answer(200, json!({ "text": text })),
            None => refuse(404, NO_SUCH_SKILL),
        }
    }

    fn patch_bot_skill(&self, bot_id: &str, slug: &str, body: BodySlice<'_>) -> Answer {
        // Original validates `enabled` BEFORE checking whether the bot exists (`bot-skills.ts:90-92`).
        let parsed = match read_body(body) {
            Ok(v) => v,
            Err(answer) => return answer,
        };
        let Some(enabled) = parsed
            .as_object()
            .and_then(|o| o.get("enabled"))
            .and_then(Value::as_bool)
        else {
            return refuse(400, "enabled must be true or false");
        };
        let store = self.store();
        if let Some(bot) = store.bot(bot_id) {
            let default_thread = get_str(bot, "threadId").unwrap_or("");
            let listed = self.list_bot_skills(&store, bot, default_thread);
            let origin = listed
                .iter()
                .find(|s| get_str(s, "name") == Some(slug))
                .and_then(|s| get_str(s, "origin"));
            if origin == Some("imported") {
                return match set_imported_skill_enabled(&store.data_dir, bot_id, slug, enabled) {
                    Ok(skill) => json_answer(200, json!({ "skill": Value::Object(skill) })),
                    Err(err) => refuse(409, &err),
                };
            }
            if origin == Some("native") {
                if let Err(err) = set_native_skill_enabled(&store.data_dir, bot_id, slug, enabled) {
                    return refuse(409, &err);
                }
                let updated = self
                    .list_bot_skills(&store, bot, default_thread)
                    .into_iter()
                    .find(|s| get_str(s, "name") == Some(slug));
                return match updated {
                    Some(skill) => json_answer(200, json!({ "skill": Value::Object(skill) })),
                    None => refuse(404, NO_SUCH_SKILL),
                };
            }
        }
        match set_skill_enabled(&store.data_dir, bot_id, slug, enabled) {
            Ok(skill) => json_answer(200, json!({ "skill": Value::Object(skill) })),
            Err(err) => refuse(404, &err),
        }
    }

    fn delete_bot_skill(&self, bot_id: &str, slug: &str) -> Answer {
        let mut store = self.store();
        let Some(bot) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        let removed = remove_skill(&store.data_dir, bot_id, slug);
        if removed.is_ok() {
            return json_answer(200, json!({ "ok": true }));
        }
        let err = removed.unwrap_err();
        if list_skills(&store.data_dir, bot_id)
            .iter()
            .any(|s| get_str(s, "name") == Some(slug))
        {
            return refuse(409, &err);
        }
        if self.skills_library_enabled {
            let assigned = bot_assigned_skills(&bot);
            if let UnassignResult::Unassigned { assigned_skills } =
                unassign_library_skill(&store.data_dir, bot_id, slug, assigned.as_deref())
            {
                if let Some(next) = assigned_skills
                    && let Err(patch_err) =
                        store.patch_bot(bot_id, &obj(json!({ "assignedSkills": next })))
                {
                    return failed(patch_err);
                }
                return json_answer(200, json!({ "ok": true }));
            }
        }
        let default_thread = get_str(&bot, "threadId").unwrap_or("");
        let listed = self.list_bot_skills(&store, &bot, default_thread);
        let origin = listed
            .iter()
            .find(|s| get_str(s, "name") == Some(slug))
            .and_then(|s| get_str(s, "origin"));
        if origin == Some("imported") {
            return refuse(
                404,
                &format!(
                    "\"{slug}\" comes from this computer and can't be removed from one bot. Turn it off instead."
                ),
            );
        }
        if origin == Some("native") {
            return refuse(
                404,
                &format!("\"{slug}\" comes from this bot's engine and can't be removed here."),
            );
        }
        refuse(404, &err)
    }

    fn get_skills_library(&self) -> Answer {
        if !self.skills_library_enabled {
            return refuse(404, SKILLS_LIBRARY_DISABLED);
        }
        let store = self.store();
        let index = read_skill_library_index(&store.data_dir);
        let mut listings = list_library_skills(&store.data_dir);
        listings.sort_by(|a, b| {
            locale_compare(
                get_str(a, "name").unwrap_or(""),
                get_str(b, "name").unwrap_or(""),
            )
        });
        let skills: Vec<Value> = listings
            .into_iter()
            .map(|listing| {
                let name = get_str(&listing, "name").unwrap_or("").to_owned();
                let entry = index.iter().find(|(k, _)| k == &name).map(|(_, e)| e);
                let every_bot = entry.and_then(|e| e.every_bot) == Some(true);
                let version = entry
                    .and_then(|e| e.package.as_ref())
                    .and_then(|p| p.get("release"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let assigned_bots: Vec<Value> = store
                    .bots
                    .iter()
                    .filter(|bot| {
                        let bot_id = get_str(bot, "id").unwrap_or("");
                        let explicit = bot_assigned_skills(bot)
                            .is_some_and(|list| list.iter().any(|s| s == &name));
                        explicit
                            || (every_bot
                                && !library_skill_opt_outs(&store.data_dir, bot_id).contains(&name))
                    })
                    .map(|bot| {
                        json!({
                            "id": get_str(bot, "id").unwrap_or(""),
                            "name": get_str(bot, "name").unwrap_or(""),
                        })
                    })
                    .collect();
                let mut wire = Obj::new();
                wire.insert("name".into(), json!(name));
                wire.insert(
                    "description".into(),
                    listing.get("description").cloned().unwrap_or(json!("")),
                );
                wire.insert(
                    "source".into(),
                    listing.get("source").cloned().unwrap_or(json!("")),
                );
                wire.insert(
                    "enabled".into(),
                    listing
                        .get("enabled")
                        .cloned()
                        .unwrap_or(Value::Bool(false)),
                );
                wire.insert("everyBot".into(), Value::Bool(every_bot));
                wire.insert(
                    "tags".into(),
                    listing.get("tags").cloned().unwrap_or_else(|| json!([])),
                );
                wire.insert("version".into(), version);
                wire.insert(
                    "importedAt".into(),
                    listing.get("importedAt").cloned().unwrap_or(json!("")),
                );
                if let Some(license) = listing
                    .get("license")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    wire.insert("license".into(), json!(license));
                }
                if let Some(compat) = listing
                    .get("compatibility")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    wire.insert("compatibility".into(), json!(compat));
                }
                wire.insert(
                    "warnings".into(),
                    listing
                        .get("warnings")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                );
                wire.insert("assignedBots".into(), Value::Array(assigned_bots));
                Value::Object(wire)
            })
            .collect();
        json_answer(200, json!({ "skills": skills }))
    }

    fn post_skills_library(&self, body: BodySlice<'_>) -> Answer {
        if !self.skills_library_enabled {
            return refuse(404, SKILLS_LIBRARY_DISABLED);
        }
        let parsed = match read_body(body) {
            Ok(v) => v,
            Err(answer) => return answer,
        };
        let Some(text) = parsed
            .as_object()
            .and_then(|o| o.get("text"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return refuse(400, "text must be the SKILL.md contents to import");
        };
        if let Err(err) = parse_skill_md(text) {
            return refuse(400, &err);
        }
        let data_dir = self.store().data_dir.clone();
        match install_library_skill(&data_dir, text, "local-import") {
            Ok(skill) => json_answer(201, json!({ "skill": Value::Object(skill) })),
            Err(err) => refuse(422, &err),
        }
    }

    fn get_skills_library_file(&self, slug: &str) -> Answer {
        if !self.skills_library_enabled {
            return refuse(404, SKILLS_LIBRARY_DISABLED);
        }
        let data_dir = self.store().data_dir.clone();
        match read_library_skill_file(&data_dir, slug) {
            Some(text) => json_answer(200, json!({ "text": text })),
            None => refuse(404, NO_SUCH_SKILL),
        }
    }

    fn patch_skills_library(&self, slug: &str, body: BodySlice<'_>) -> Answer {
        if !self.skills_library_enabled {
            return refuse(404, SKILLS_LIBRARY_DISABLED);
        }
        let parsed = match read_body(body) {
            Ok(v) => v,
            Err(answer) => return answer,
        };
        let bad = || refuse(400, "enabled or everyBot must be true or false");
        let Some(map) = parsed.as_object() else {
            return bad();
        };
        let enabled = match map.get("enabled") {
            None => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => return bad(),
        };
        let every_bot = match map.get("everyBot") {
            None => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => return bad(),
        };
        if enabled.is_some() == every_bot.is_some() {
            return bad();
        }
        let data_dir = self.store().data_dir.clone();
        let result = match (enabled, every_bot) {
            (Some(flag), None) => set_library_skill_review_state(
                &data_dir,
                slug,
                if flag { "approved" } else { "disabled" },
            ),
            (None, Some(flag)) => set_library_skill_every_bot(&data_dir, slug, flag),
            _ => unreachable!(),
        };
        match result {
            Ok(skill) => json_answer(200, json!({ "skill": Value::Object(skill) })),
            Err(err) => refuse(404, &err),
        }
    }

    fn put_bot_skills_library(&self, bot_id: &str, body: BodySlice<'_>) -> Answer {
        if !self.skills_library_enabled {
            return refuse(404, SKILLS_LIBRARY_DISABLED);
        }
        let mut store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let parsed = match read_body(body) {
            Ok(v) => v,
            Err(answer) => return answer,
        };
        let bad = || refuse(400, "skills must be a list of skill names");
        let Some(items) = parsed
            .as_object()
            .and_then(|o| o.get("skills"))
            .and_then(Value::as_array)
        else {
            return bad();
        };
        if items.len() > 200 {
            return bad();
        }
        let mut names = Vec::with_capacity(items.len());
        let mut seen = HashSet::new();
        for item in items {
            let Some(s) = item.as_str() else {
                return bad();
            };
            let len = utf16_len(s);
            if !(1..=64).contains(&len) {
                return bad();
            }
            if seen.insert(s.to_owned()) {
                names.push(s.to_owned());
            }
        }
        let index = read_skill_library_index(&store.data_dir);
        let known: HashSet<&str> = index.iter().map(|(k, _)| k.as_str()).collect();
        let unknown: Vec<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|n| !known.contains(n))
            .collect();
        if !unknown.is_empty() {
            return refuse(422, &format!("not in the library: {}", unknown.join(", ")));
        }
        for name in &names {
            set_library_skill_opt_out(&store.data_dir, bot_id, name, false);
        }
        if let Err(err) = store.patch_bot(bot_id, &obj(json!({ "assignedSkills": names }))) {
            return failed(err);
        }
        json_answer(200, json!({ "assignedSkills": names }))
    }

    fn share_learned_skills_enabled(&self) -> bool {
        if !self.skills_library_enabled {
            return false;
        }
        let cfg = self.live_config_json();
        cfg.get("features")
            .and_then(Value::as_object)
            .and_then(|f| f.get("shareLearnedSkills"))
            .and_then(Value::as_str)
            != Some("off")
    }

    fn post_bot_skill_share(&self, bot_id: &str, _slug: &str) -> Answer {
        if !self.share_learned_skills_enabled() {
            return refuse(404, SHARE_LEARNED_SKILLS_DISABLED);
        }
        let store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        Answer::NotPorted("sharing a learned skill from a bot to the library".to_owned())
    }

    fn post_thread_share_skill(&self, _thread_id: &str, body: BodySlice<'_>) -> Answer {
        if !self.share_learned_skills_enabled() {
            return refuse(404, SHARE_LEARNED_SKILLS_DISABLED);
        }
        let parsed = match read_body(body) {
            Ok(v) => v,
            Err(answer) => return answer,
        };
        let req_id = parsed
            .as_object()
            .and_then(|o| o.get("requestId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if req_id.is_empty() {
            return refuse(400, "requestId is required");
        }
        Answer::NotPorted("sharing a learned skill from a conversation receipt".to_owned())
    }
}
