//! Bot collection and single-bot routes (`server/routes/threads.ts`, `bots-create.ts`,
//! `bot-patch.ts`, `bot-lifecycle.ts`).

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::bot_cwd::validate_bot_cwd;
use crate::bot_link_protocol::LINK_PREFIX;
use crate::bot_presets::{PRESET_UNAVAILABLE_MESSAGE, has_preset};
use crate::js::{
    Obj, clean, clean_bot_obj, clean_bot_value, get, get_str, obj, stringify_raw, trim, truthy,
    undefined, utf16_len,
};
use crate::profile::{
    fits_on_one_line, one_of, parse_profile_patch, parse_profile_patch_opts, profile_snapshot,
    record_profile_change_as,
};
use crate::prompt::parse_tools_off;
use crate::store::Store;
use crate::turn::App;
use crate::visibility::{BotVisibility, Viewer, VisibleSet, parse_visibility, read_sections};
use crate::wire::approval_mode_for;
use crate::words;

use super::bot_settings::{
    EFFORT_LEVELS, MAX_ALWAYS_ALLOW, ModelCheckResult, check_pinned_client_thread,
    checked_model_selection, is_bot_live_voice, is_model_variant, normalize_outbound_policy,
    requested_task_bot, supports_approval_mode_for_engine, user_error_answer,
};
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, BodySlice, NO_SUCH_BOT, failed, is_id, json_answer, param, read_body, refuse};

/// `MAX_WORKSPACE_BOTS`.
const MAX_WORKSPACE_BOTS: usize = 100;

/// `MAUS_COLOR_NAMES`.
const MAUS_COLORS: [&str; 12] = [
    "green", "blue", "red", "orange", "purple", "cyan", "pink", "yellow", "teal", "coral",
    "silver", "chrome",
];

/// `PATCH /api/bots/{id}` fields that depend on unported subsystems (connectors, MCP registry,
/// browser profiles, VPS SSH lifecycle, tool scopes, fallback engine registry).
const UNPORTED_BOT_PATCH_FIELDS: [&str; 8] = [
    "fallback",
    "connectorScopes",
    "connectorTools",
    "phoneApps",
    "toolScope",
    "mcpServers",
    "browserProfile",
    "vpsAlias",
];

/// Retired fields stripped by `botDefaultsProfileSchema` (`server/new-bot-defaults.ts:23`).
const RETIRED_BOT_DEFAULT_FIELDS: [&str; 2] = ["approvePeerComms", "peers"];

/// All fields accepted by `botDefaultsProfileSchema.strict()`.
const BOT_DEFAULTS_PROFILE_FIELDS: [&str; 36] = [
    "name",
    "title",
    "description",
    "soul",
    "notifications",
    "avatarUrl",
    "avatarCrop",
    "avatarZoom",
    "avatarFocusX",
    "avatarFocusY",
    "mascotBody",
    "mascotFaceColor",
    "voice",
    "speakReplies",
    "replyStyle",
    "section",
    "color",
    "mascotExpression",
    "modelSelection",
    "computer",
    "cloudBackend",
    "autoStartVps",
    "cwd",
    "approvalMode",
    "alwaysAllow",
    "chiefOfStaff",
    "managedSections",
    "composio",
    "browser",
    "browserProfile",
    "mcpServers",
    "toolScope",
    "parkDirectMessages",
    "voiceNotes",
    "voiceNoteEveryReply",
    "helperModel",
];

fn is_own_id(s: &str) -> bool {
    (8..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_preset_id(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_approval_mode(value: &Value) -> Option<&'static str> {
    match value.as_str()? {
        "ask" => Some("ask"),
        "edits" => Some("edits"),
        "auto" => Some("auto"),
        "full" => Some("full"),
        "custom" => Some("custom"),
        _ => None,
    }
}

/// `keptBotIds(body, store)` (`server/routes/bots-create.ts:66-85`).
fn kept_bot_ids(body: &Obj, store: &Store) -> Result<(Option<String>, Option<String>), Answer> {
    let raw_id = body.get("id");
    let raw_thread = body.get("threadId");
    if raw_id.is_none() && raw_thread.is_none() {
        return Ok((None, None));
    }
    let Some(id) = raw_id.and_then(Value::as_str).filter(|s| is_own_id(s)) else {
        return Err(refuse(
            400,
            "id and threadId must be ids of letters, digits, - and _ (8 to 128)",
        ));
    };
    let thread_id = match raw_thread {
        None => None,
        Some(Value::String(t)) if is_own_id(t) => Some(t.as_str()),
        Some(_) => {
            return Err(refuse(
                400,
                "id and threadId must be ids of letters, digits, - and _ (8 to 128)",
            ));
        }
    };
    if id.to_ascii_lowercase().starts_with(LINK_PREFIX) {
        return Err(refuse(
            400,
            &format!(
                "id must not begin with \"{LINK_PREFIX}\": that is how a bot in another place is addressed here"
            ),
        ));
    }
    let folded = id.to_ascii_lowercase();
    if store.bot(id).is_some()
        || store.bot_by_thread(id).is_some()
        || store
            .bots
            .iter()
            .any(|b| get_str(b, "id").is_some_and(|bid| bid.to_ascii_lowercase() == folded))
    {
        return Err(refuse(409, "a bot with this id already exists here"));
    }
    if let Some(tid) = thread_id
        && (tid == id || store.bot(tid).is_some() || store.bot_by_thread(tid).is_some())
    {
        return Err(refuse(409, "this conversation id is already used here"));
    }
    Ok((Some(id.to_owned()), thread_id.map(str::to_owned)))
}

/// Validates an object against `botDefaultsProfileSchema.strict()` (`server/new-bot-defaults.ts:32-58`).
fn parse_bot_defaults_profile(raw: &Value) -> Result<Obj, Answer> {
    let Some(raw_obj) = raw.as_object() else {
        return Err(refuse(400, "the bot is not valid"));
    };
    let mut cleaned = Obj::new();
    for (k, v) in raw_obj {
        if !RETIRED_BOT_DEFAULT_FIELDS.contains(&k.as_str()) {
            cleaned.insert(k.clone(), v.clone());
        }
    }
    // Check unrecognized keys (`unrecognized_keys`).
    for key in cleaned.keys() {
        if !BOT_DEFAULTS_PROFILE_FIELDS.contains(&key.as_str()) {
            return Err(refuse(400, &format!("unsupported bot field: {key}")));
        }
    }
    let mut out = Obj::new();
    // Validate `profilePatchSchema` fields in order, except `name` allows empty string here
    // (stripped afterwards by `resolveBotCreationDefaults`).
    if let Some(name) = cleaned.get("name") {
        let Some(text) = name.as_str() else {
            return Err(refuse(400, "name must be a string"));
        };
        if utf16_len(text) > 100 {
            return Err(user_error_answer(
                400,
                "serverError.botDefaults.nameLength",
                "name must be at most 100 characters".to_owned(),
                None,
            ));
        }
        if !fits_on_one_line(text) {
            return Err(refuse(400, "name must fit on one line"));
        }
        out.insert("name".into(), Value::String(text.to_owned()));
    }
    // Validate the remaining 14 `profilePatchSchema` fields.
    let mut non_name_profile = Obj::new();
    for (k, v) in &cleaned {
        if k != "name" && crate::profile::SCHEMA_FIELDS.contains(&k.as_str()) {
            non_name_profile.insert(k.clone(), v.clone());
        }
    }
    let parsed_profile = match parse_profile_patch(&non_name_profile) {
        Ok(p) => p,
        Err(err) => {
            // `settingsError` checks if message starts with field name; otherwise `<field> is not valid`.
            return Err(refuse(400, &err));
        }
    };
    for (k, v) in parsed_profile {
        out.insert(k, v);
    }
    if let Some(section) = cleaned.get("section") {
        let Some(s) = section.as_str() else {
            return Err(refuse(400, "section must be a string"));
        };
        let trimmed = trim(s);
        if utf16_len(trimmed) > 60 {
            return Err(user_error_answer(
                400,
                "serverError.botDefaults.sectionLength",
                "section must be at most 60 characters".to_owned(),
                None,
            ));
        }
        out.insert("section".into(), json!(trimmed));
    }
    if let Some(color) = cleaned.get("color") {
        if !color.as_str().is_some_and(|c| MAUS_COLORS.contains(&c)) {
            return Err(refuse(400, "color is not valid"));
        }
        out.insert("color".into(), color.clone());
    }
    if let Some(expr) = cleaned.get("mascotExpression") {
        if !expr.is_null() && !expr.as_str().is_some_and(|s| utf16_len(s) <= 60) {
            return Err(refuse(400, "mascotExpression is not valid"));
        }
        out.insert("mascotExpression".into(), expr.clone());
    }
    if let Some(ms) = cleaned.get("modelSelection") {
        let Some(mo) = ms.as_object() else {
            return Err(refuse(400, "modelSelection is not valid"));
        };
        for key in mo.keys() {
            if !matches!(key.as_str(), "instanceId" | "model" | "effort" | "variant") {
                return Err(refuse(400, &format!("unsupported bot field: {key}")));
            }
        }
        let Some(inst) = mo
            .get("instanceId")
            .and_then(Value::as_str)
            .map(trim)
            .filter(|s| !s.is_empty() && utf16_len(s) <= 200)
        else {
            return Err(refuse(400, "modelSelection.instanceId is not valid"));
        };
        let Some(model) = mo
            .get("model")
            .and_then(Value::as_str)
            .map(trim)
            .filter(|s| !s.is_empty() && utf16_len(s) <= 500)
        else {
            return Err(refuse(400, "modelSelection.model is not valid"));
        };
        let mut norm = obj(json!({ "instanceId": inst, "model": model }));
        if let Some(eff) = mo.get("effort") {
            if !eff.as_str().is_some_and(|e| EFFORT_LEVELS.contains(&e)) {
                return Err(refuse(400, "modelSelection.effort is not valid"));
            }
            norm.insert("effort".into(), eff.clone());
        }
        if let Some(var) = mo.get("variant") {
            if !is_model_variant(var) {
                return Err(refuse(400, "modelSelection.variant is not valid"));
            }
            norm.insert("variant".into(), var.clone());
        }
        if norm.contains_key("effort") && norm.contains_key("variant") {
            return Err(refuse(400, "modelSelection is not valid"));
        }
        out.insert("modelSelection".into(), Value::Object(norm));
    }
    if let Some(comp) = cleaned.get("computer") {
        let ok = comp.is_null()
            || comp
                .as_str()
                .is_some_and(|s| matches!(s, "cloud" | "vm" | "local" | "browser" | "off"));
        if !ok {
            return Err(refuse(400, "computer is not valid"));
        }
        out.insert("computer".into(), comp.clone());
    }
    if let Some(cb) = cleaned.get("cloudBackend") {
        if !cb.as_str().is_some_and(|s| matches!(s, "box" | "vps")) {
            return Err(refuse(400, "cloudBackend is not valid"));
        }
        out.insert("cloudBackend".into(), cb.clone());
    }
    if let Some(cwd) = cleaned.get("cwd") {
        if !cwd.is_null() && !cwd.as_str().is_some_and(|s| utf16_len(s) <= 4096) {
            return Err(refuse(400, "cwd is not valid"));
        }
        out.insert("cwd".into(), cwd.clone());
    }
    if let Some(mode) = cleaned.get("approvalMode") {
        if is_approval_mode(mode).is_none() {
            return Err(refuse(400, "approvalMode is not valid"));
        }
        out.insert("approvalMode".into(), mode.clone());
    }
    if let Some(aa) = cleaned.get("alwaysAllow") {
        let ok = aa.as_array().is_some_and(|arr| {
            arr.len() <= 200
                && arr
                    .iter()
                    .all(|v| v.as_str().is_some_and(|s| utf16_len(s) <= 500))
        });
        if !ok {
            return Err(refuse(400, "alwaysAllow is not valid"));
        }
        out.insert("alwaysAllow".into(), aa.clone());
    }
    if let Some(ms) = cleaned.get("managedSections") {
        let ok = ms.as_array().is_some_and(|arr| {
            arr.len() <= 100
                && arr
                    .iter()
                    .all(|v| v.as_str().is_some_and(|s| utf16_len(s) <= 60))
        });
        if !ok {
            return Err(refuse(400, "managedSections is not valid"));
        }
        out.insert("managedSections".into(), ms.clone());
    }
    if let Some(bp) = cleaned.get("browserProfile") {
        if !bp.is_null() && !bp.as_str().is_some_and(|s| utf16_len(s) <= 100) {
            return Err(refuse(400, "browserProfile is not valid"));
        }
        out.insert("browserProfile".into(), bp.clone());
    }
    if let Some(mcp) = cleaned.get("mcpServers") {
        let ok = mcp.is_null()
            || mcp.as_array().is_some_and(|arr| {
                arr.len() <= 100
                    && arr
                        .iter()
                        .all(|v| v.as_str().is_some_and(|s| utf16_len(s) <= 100))
            });
        if !ok {
            return Err(refuse(400, "mcpServers is not valid"));
        }
        out.insert("mcpServers".into(), mcp.clone());
    }
    if let Some(ts) = cleaned.get("toolScope") {
        if !ts.is_null() {
            return Err(Answer::NotPorted(
                "creating a bot with settings.toolScope".to_owned(),
            ));
        }
        out.insert("toolScope".into(), Value::Null);
    }
    for (field, err) in [
        ("autoStartVps", "autoStartVps is not valid"),
        ("chiefOfStaff", "chiefOfStaff is not valid"),
        ("composio", "composio is not valid"),
        ("browser", "browser is not valid"),
        ("parkDirectMessages", "parkDirectMessages is not valid"),
        ("voiceNotes", "voiceNotes must be true or false"),
        ("helperModel", "helperModel is not valid"),
    ] {
        if let Some(v) = cleaned.get(field) {
            if !v.is_boolean() {
                return Err(refuse(400, err));
            }
            out.insert(field.to_owned(), v.clone());
        }
    }
    if let Some(v) = cleaned.get("voiceNoteEveryReply") {
        if !v.is_null() && !v.is_boolean() {
            return Err(refuse(
                400,
                "voiceNoteEveryReply must be true, false or null",
            ));
        }
        out.insert("voiceNoteEveryReply".into(), v.clone());
    }
    Ok(out)
}

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/bots",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.list_bots(req.query, &req.viewer)),
    },
    RouteSpec {
        label: "POST /api/bots",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| {
            app.create_bot(
                req.body_slice(),
                req.is_paired_session,
                req.is_admin,
                req.companion,
            )
        }),
    },
    RouteSpec {
        label: "GET /api/bots/{id}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| app.show_bot(p[0], req.query, &req.viewer)),
    },
    RouteSpec {
        label: "PATCH /api/bots/{id}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| {
            app.patch_bot(
                p[0],
                req.body_slice(),
                &req.viewer,
                req.is_paired_session,
                req.is_admin,
                req.companion,
                req.has_origin,
            )
        }),
    },
    RouteSpec {
        label: "DELETE /api/bots/{id}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id]),
        paired_allowed: true,
        handler: RouteHandler::Async(|app, req, p| {
            Box::pin(async move {
                app.delete_bot(p[0], req.is_paired_session, req.is_admin)
                    .await
            })
        }),
    },
];

impl App {
    fn list_bots(&self, query: &str, viewer: &Viewer) -> Answer {
        let limit = match Self::page_limit(query, "messages") {
            Ok(limit) => limit,
            Err(answer) => return answer,
        };
        let tail = match Self::page_limit(query, "tail") {
            Ok(tail) => tail,
            Err(answer) => return answer,
        };
        let open_param = param(query, "open");
        let open: HashSet<&str> = open_param
            .as_deref()
            .map(|raw| raw.split(',').collect())
            .unwrap_or_default();
        let mut store = self.store();
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        let ids: Vec<String> = store
            .bots
            .iter()
            .filter(|bot| visible.bot(bot))
            .filter_map(|bot| get_str(bot, "id").map(str::to_owned))
            .collect();
        let mut bots = Vec::with_capacity(ids.len());
        let mut control = Obj::new();
        for id in &ids {
            let bot_tail = if open.contains(id.as_str()) {
                None
            } else {
                tail
            };
            match store.shown_bot_for_tail(id, limit, bot_tail, &visible) {
                Ok(bot) => bots.push(bot),
                Err(error) => return failed(error),
            }
            // Nothing holds a bot's computer here: computer use is not ported.
            control.insert(id.clone(), json!({ "held": false, "helpReason": null }));
        }
        let sections = visible.sections(&read_sections(&store.data_dir), &store.bots);
        let queued = self.public_bot_queued_messages(&store, Some(&visible));
        json_answer(
            200,
            json!({
                "bots": bots,
                "botQueuedMessages": Value::Object(queued),
                "sections": sections,
                "groups": [],
                "computerControl": control,
                "together": { "newBot": true },
            }),
        )
    }

    fn show_bot(&self, id: &str, query: &str, viewer: &Viewer) -> Answer {
        let mut store = self.store();
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        let Some(bot) = store.bot(id) else {
            return refuse(404, NO_SUCH_BOT);
        };
        if !visible.bot(bot) {
            return refuse(404, NO_SUCH_BOT);
        }
        let limit = match Self::page_limit(query, "messages") {
            Ok(limit) => limit,
            Err(answer) => return answer,
        };
        match store.shown_bot_for(id, limit, &visible) {
            Ok(bot) => json_answer(200, json!({ "bot": bot })),
            Err(error) => failed(error),
        }
    }

    /// `POST /api/bots` (`server/routes/bots-create.ts`).
    fn create_bot(
        &self,
        body: BodySlice<'_>,
        is_paired_session: bool,
        is_admin: bool,
        companion: bool,
    ) -> Answer {
        let body_val = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Some(raw_body) = body_val.as_object() else {
            return refuse(400, "bot must be a JSON object");
        };
        if companion {
            let mut asked = Obj::new();
            if let Some(Value::Object(settings)) = raw_body.get("settings") {
                for (key, value) in settings {
                    asked.insert(key.clone(), value.clone());
                }
            }
            for (key, value) in raw_body {
                if !matches!(key.as_str(), "id" | "threadId" | "useDefaults" | "settings") {
                    asked.insert(key.clone(), value.clone());
                }
            }
            if let Some(field) = auth_rs::admin_only_bot_setting(&asked) {
                return refuse(
                    403,
                    &format!(
                        "forbidden: a paired device may say who a new bot is and how it looks, not \"{field}\"; set that on the host computer"
                    ),
                );
            }
        }
        if is_paired_session && !is_admin {
            return refuse(403, "forbidden: this session lacks the admin scope");
        }
        let mut store = self.store();
        let (kept_id, kept_thread_id) = match kept_bot_ids(raw_body, &store) {
            Ok(ids) => ids,
            Err(answer) => return answer,
        };
        if let Some(use_defaults) = raw_body.get("useDefaults")
            && !use_defaults.is_boolean()
        {
            return refuse(400, "useDefaults must be true or false");
        }
        let use_defaults = raw_body.get("useDefaults").and_then(Value::as_bool) != Some(false);
        let cfg = self.live_config_json();
        let has_saved_defaults = cfg.get("newBotDefaults").is_some_and(|v| !v.is_null());
        if use_defaults && (!self.plain_new_bots || has_saved_defaults) {
            return Answer::NotPorted(
                "creating a bot where config.json saves New bot defaults".to_owned(),
            );
        }
        let raw_settings = raw_body
            .get("settings")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let explicit = match parse_bot_defaults_profile(&raw_settings) {
            Ok(p) => p,
            Err(answer) => return answer,
        };
        // Lift only top-level `["name", "title", "description", "modelSelection", "section"]`.
        let mut merged_profile = explicit;
        for key in ["name", "title", "description", "modelSelection", "section"] {
            if let Some(val) = raw_body.get(key) {
                let lifted = if key == "section" && val.is_null() {
                    Value::String(String::new())
                } else {
                    val.clone()
                };
                merged_profile.insert(key.to_owned(), lifted);
            }
        }
        let mut settings = match parse_bot_defaults_profile(&Value::Object(merged_profile)) {
            Ok(p) => p,
            Err(answer) => return answer,
        };
        if settings
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| trim(n).is_empty())
        {
            settings.shift_remove("name");
        }

        if let Some(raw_preset) = raw_body.get("preset") {
            let Some(preset_id) = raw_preset.as_str().filter(|s| is_preset_id(s)) else {
                return refuse(400, "preset must be a preset id from New bot");
            };
            if !has_preset(&store.data_dir, preset_id) {
                return refuse(404, PRESET_UNAVAILABLE_MESSAGE);
            }
            return Answer::NotPorted(format!("creating a bot from preset \"{preset_id}\""));
        }

        // `body = { ...body, ...settings, name: settings.name }`
        let mut effective_body = raw_body.clone();
        effective_body.shift_remove("id");
        effective_body.shift_remove("threadId");
        for (k, v) in &settings {
            effective_body.insert(k.clone(), v.clone());
        }
        if let Some(n) = settings.get("name") {
            effective_body.insert("name".into(), n.clone());
        } else {
            effective_body.shift_remove("name");
        }

        if get_str(&settings, "approvalMode") == Some("custom") {
            return refuse(
                403,
                "Custom approval requires the desktop permission flow. Use the bot creation dialog or choose another level for API creation.",
            );
        }
        if get_str(&settings, "computer") == Some("local")
            && get_str(&settings, "approvalMode") == Some("auto")
            && effective_body.get("acknowledgeLocalAuto") != Some(&Value::Bool(true))
        {
            return refuse(
                400,
                "Auto mode on this computer requires confirming the warning first (acknowledgeLocalAuto)",
            );
        }
        if let Some(avatar_url) = get_str(&settings, "avatarUrl").filter(|s| !s.is_empty())
            && !self.stored_avatar_exists(avatar_url)
        {
            return refuse(400, "avatarUrl must reference an existing stored image");
        }
        if let Some(bp) =
            get_str(&settings, "browserProfile").filter(|s| !s.is_empty() && *s != "guest")
        {
            let exists = cfg
                .get("browserProfiles")
                .and_then(Value::as_array)
                .is_some_and(|list| {
                    list.iter()
                        .any(|p| p.get("id").and_then(Value::as_str) == Some(bp))
                });
            if !exists {
                return refuse(400, "browserProfile must name an existing browser profile");
            }
        }
        if let Some(mcp_list) = settings.get("mcpServers").and_then(Value::as_array) {
            if mcp_list.len() > 100 {
                return refuse(400, "Invalid MCP server selection");
            }
            let valid_name = |s: &str| {
                (1..=32).contains(&s.len())
                    && s.as_bytes().first().is_some_and(|b| b.is_ascii_lowercase())
                    && s.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'
                    })
            };
            if mcp_list.iter().any(|v| !v.as_str().is_some_and(valid_name)) {
                return refuse(400, "Invalid MCP server selection");
            }
        }
        if let Some(managed) = settings.get("managedSections").and_then(Value::as_array)
            && !managed.is_empty()
        {
            let existing_sections = store.sections();
            let chief_flag = settings.get("chiefOfStaff") == Some(&Value::Bool(true));
            let missing_section = managed.iter().any(|item| {
                let s = item.as_str().unwrap_or("");
                !s.is_empty() && !existing_sections.iter().any(|e| e == s)
            });
            if !chief_flag || missing_section {
                return user_error_answer(
                    400,
                    "serverError.department.chiefOnlyExtra",
                    "Only a Chief may manage existing additional departments".to_owned(),
                    None,
                );
            }
            if effective_body.get("acknowledgePeerScope") != Some(&Value::Bool(true)) {
                return user_error_answer(
                    400,
                    "serverError.department.confirmExtra",
                    "Confirm additional department access (acknowledgePeerScope)".to_owned(),
                    None,
                );
            }
            if !is_paired_session
                && !self.desktop_managed
                && store.bots.iter().any(|b| truthy(get(b, "busy")))
            {
                return refuse(
                    409,
                    "Stop running bots before granting access to another department",
                );
            }
        }
        let checked_cwd = match validate_bot_cwd(settings.get("cwd").unwrap_or(&Value::Null)) {
            Ok(cwd) => cwd,
            Err(error) => return refuse(400, &error),
        };
        if let Some(req_avail) = effective_body.get("requireAvailableModel")
            && !req_avail.is_boolean()
        {
            return refuse(400, "requireAvailableModel must be true or false");
        }
        let require_available_model =
            effective_body.get("requireAvailableModel") == Some(&Value::Bool(true));
        if require_available_model && !effective_body.contains_key("modelSelection") {
            return refuse(400, "requireAvailableModel requires modelSelection");
        }
        let mut profile_input = Obj::new();
        for key in ["name", "title", "description"] {
            if let Some(val) = effective_body.get(key) {
                profile_input.insert(key.to_owned(), val.clone());
            }
        }
        let parsed_profile = match parse_profile_patch_opts(&profile_input, true) {
            Ok(p) => p,
            Err(error) => return refuse(400, &error),
        };
        let section: Option<String> = match effective_body.get("section") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = trim(s);
                if trimmed.is_empty() {
                    None
                } else if utf16_len(trimmed) > 60 {
                    return refuse(400, "section must be at most 60 characters");
                } else {
                    Some(trimmed.to_owned())
                }
            }
            Some(_) => return refuse(400, "section must be a string"),
        };
        if let Some(reports_to) = effective_body.get("reportsTo")
            && !reports_to.is_null()
        {
            return user_error_answer(
                400,
                "serverError.owner.teamOnly",
                "Only a team's bots report to someone.".to_owned(),
                None,
            );
        }
        let selection = match effective_body.get("modelSelection") {
            None => Value::Object(store.default_selection.clone()),
            Some(raw_sel) => {
                match checked_model_selection(self, raw_sel, None, require_available_model) {
                    ModelCheckResult::Ok(sel) => Value::Object(sel),
                    ModelCheckResult::Refuse(answer) => return answer,
                    ModelCheckResult::NotPorted(reason) => return Answer::NotPorted(reason),
                }
            }
        };
        if store.bots.len() >= MAX_WORKSPACE_BOTS {
            return refuse(
                409,
                &format!(
                    "This workspace already has {MAX_WORKSPACE_BOTS} bots, the most one workspace holds (bots in the archive count too). To add another, delete a bot you no longer need, or create the new bots in another workspace."
                ),
            );
        }
        let created_visibility = match effective_body.get("visibility") {
            None => None,
            Some(raw_vis) => match parse_visibility(raw_vis) {
                Ok(BotVisibility::Everyone) => Some(json!("everyone")),
                Ok(BotVisibility::Admins) => Some(json!("admins")),
                Ok(BotVisibility::People(people)) => Some(json!({ "people": people })),
                Err(error) => return refuse(400, &error),
            },
        };
        // `freshLook`: only when not keeping an existing id and neither color nor mascotBody was named.
        let use_fresh_look = kept_id.is_none()
            && !settings.contains_key("color")
            && !settings.contains_key("mascotBody");
        let fresh_color = use_fresh_look
            .then(|| words::fresh_color(store.bots.iter().filter_map(|bot| get_str(bot, "color"))));
        let mut profile = parsed_profile;
        if let Some(soul) = settings.get("soul") {
            profile.insert("soul".into(), soul.clone());
        }
        if let Some(sec) = &section {
            profile.insert("section".into(), json!(sec));
        }
        profile.insert("modelSelection".into(), selection);
        if let Some(color) = settings.get("color").cloned() {
            profile.insert("color".into(), color);
        } else if let Some(c) = fresh_color {
            profile.insert("color".into(), json!(c));
        }
        if let Some(mb) = settings.get("mascotBody").cloned() {
            profile.insert("mascotBody".into(), mb);
        } else if use_fresh_look {
            profile.insert("mascotBody".into(), json!(words::DEFAULT_MASCOT_BODY));
        }
        if let Some(vis) = created_visibility {
            profile.insert("visibility".into(), vis);
        }
        // Build `settle` matching `bots-create.ts:216-228`.
        let mut settle = Obj::new();
        for (k, v) in &settings {
            if !matches!(
                k.as_str(),
                "chiefOfStaff" | "managedSections" | "toolScope" | "name" | "modelSelection"
            ) {
                settle.insert(k.clone(), v.clone());
            }
        }
        settle.insert(
            "section".into(),
            section.clone().map_or_else(undefined, Value::String),
        );
        let settle_expr = settings
            .get("mascotExpression")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(undefined);
        settle.insert("mascotExpression".into(), settle_expr);
        let settle_avatar = get_str(&settings, "avatarUrl")
            .filter(|s| !s.is_empty())
            .map_or_else(undefined, |s| Value::String(s.to_owned()));
        settle.insert("avatarUrl".into(), settle_avatar);
        let settle_computer = settings
            .get("computer")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(undefined);
        settle.insert("computer".into(), settle_computer);
        settle.insert(
            "cwd".into(),
            checked_cwd.map_or_else(undefined, Value::String),
        );
        let settle_mcp = settings
            .get("mcpServers")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(undefined);
        settle.insert("mcpServers".into(), settle_mcp);
        let settle_bp = get_str(&settings, "browserProfile")
            .filter(|s| !s.is_empty())
            .map_or_else(undefined, |s| Value::String(s.to_owned()));
        settle.insert("browserProfile".into(), settle_bp);
        let settle_vn = settings
            .get("voiceNoteEveryReply")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(undefined);
        settle.insert("voiceNoteEveryReply".into(), settle_vn);
        settle.insert(
            "autoApprove".into(),
            Value::Bool(get_str(&settings, "approvalMode") == Some("auto")),
        );

        let seed_messages = kept_id.is_none();
        let made = match store.create_bot_with_ids(
            &profile,
            kept_id,
            kept_thread_id,
            seed_messages,
            Some(settle),
        ) {
            Ok(made) => made,
            Err(error) => return failed(error),
        };
        let (id, thread_id) = (
            get_str(&made, "id").unwrap_or("").to_owned(),
            get_str(&made, "threadId").unwrap_or("").to_owned(),
        );
        let mut warnings: Vec<String> = Vec::new();
        if settings.get("chiefOfStaff") == Some(&Value::Bool(true)) {
            let managed = settings
                .get("managedSections")
                .cloned()
                .unwrap_or_else(|| json!([]));
            if store
                .patch_bot(&id, &obj(json!({ "managedSections": managed })))
                .and_then(|()| store.set_chief_of_staff_scoped(Some(&id), None).map(|_| ()))
                .is_err()
            {
                warnings.push(
                    "Bot created; review its Chief of Staff setting before delegating work."
                        .to_owned(),
                );
            }
        }
        let Some(bot) = store.bot(&id).cloned() else {
            return failed("the new bot is gone".to_owned());
        };
        let mut wired = store.wire_bot(&bot, None);
        let messages: Vec<Value> = match store.messages_for(&thread_id) {
            Ok(messages) => messages
                .iter()
                .map(|message| clean(&Value::Object(message.clone())))
                .collect(),
            Err(error) => return failed(error),
        };
        wired.insert("messages".into(), Value::Array(messages));
        let leaf = match store.active_leaf(&thread_id) {
            Ok(leaf) => leaf,
            Err(error) => return failed(error),
        };
        wired.insert(
            "activeLeafId".into(),
            leaf.map_or(Value::Null, Value::String),
        );
        let mut response = Obj::new();
        if !warnings.is_empty() {
            response.insert("warnings".into(), json!(warnings));
        }
        response.insert("bot".into(), clean_bot_value(&wired));
        json_answer(201, Value::Object(response))
    }

    /// `PATCH /api/bots/{id}` (`server/routes/bot-patch.ts`).
    #[allow(clippy::too_many_arguments)]
    fn patch_bot(
        &self,
        bot_id: &str,
        body: BodySlice<'_>,
        viewer: &Viewer,
        is_paired_session: bool,
        is_admin: bool,
        companion: bool,
        has_origin: bool,
    ) -> Answer {
        let body_value = match read_body(body) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Some(body) = body_value.as_object() else {
            return refuse(400, "body must be a JSON object");
        };
        if ((is_paired_session && !is_admin) || companion)
            && let Some(field) = auth_rs::member_bot_patch_violation(
                &body_value,
                auth_rs::BotAccessLevel::Chat,
                false,
                false,
            )
        {
            let message = if companion {
                format!(
                    "forbidden: a paired device may change how a bot looks, not \"{field}\"; change it on the host computer"
                )
            } else {
                format!(
                    "forbidden: this session may change how a bot looks, not \"{field}\" (needs the admin scope)"
                )
            };
            return refuse(403, &message);
        }
        let mut store = self.store();
        let existing = store.bot(bot_id).cloned();
        if let Some(key) = body
            .keys()
            .find(|key| UNPORTED_BOT_PATCH_FIELDS.contains(&key.as_str()))
        {
            return match existing {
                Some(_) => Answer::NotPorted(format!("changing a bot's \"{key}\"")),
                None => Answer::Pass,
            };
        }
        if body
            .get("color")
            .is_some_and(|color| !color.as_str().is_some_and(|c| MAUS_COLORS.contains(&c)))
        {
            return refuse(400, &format!("color must be {}", one_of(&MAUS_COLORS)));
        }
        if body.get("mascotExpression").is_some_and(|expression| {
            !expression.is_null()
                && !expression
                    .as_str()
                    .is_some_and(|state| utf16_len(state) <= 80)
        }) {
            return refuse(
                400,
                "mascotExpression must be null or a state name of at most 80 characters",
            );
        }
        if body
            .get("pinned")
            .is_some_and(|pinned| !pinned.is_boolean())
        {
            return refuse(400, "pinned must be true or false");
        }
        // `defaultBotPatchRefusal`.
        let is_default = existing
            .as_ref()
            .is_some_and(|bot| truthy(get(bot, "defaultBot")));
        for key in ["sidebarHidden", "welcomed"] {
            if body.get(key).is_some_and(|value| !value.is_boolean()) {
                return refuse(400, &format!("{key} must be true or false"));
            }
        }
        if (body.contains_key("sidebarHidden") || body.contains_key("welcomed")) && !is_default {
            return refuse(
                400,
                "Only MausBot is hidden this way; archive or delete other bots.",
            );
        }
        if body.get("defaultBot").is_some_and(|mark| !mark.is_null()) {
            return refuse(
                400,
                "defaultBot can only be cleared (null), never set by a patch",
            );
        }
        let hides = body.get("hidden") == Some(&Value::Bool(true));
        if hides && is_default {
            let name = existing
                .as_ref()
                .and_then(|bot| get_str(bot, "name"))
                .unwrap_or("");
            return refuse(
                400,
                &format!(
                    "{name} can't be deleted or archived. To take it off the sidebar, choose Hide in its menu, or turn off \"Show {name} in the sidebar\" in Settings → General."
                ),
            );
        }
        let raw_selection = body.get("modelSelection");
        if body.contains_key("threadId") && raw_selection.is_none() {
            return refuse(400, "threadId goes with modelSelection");
        }
        if raw_selection.is_some()
            && let Err(answer) = check_pinned_client_thread(
                &store,
                bot_id,
                body.contains_key("threadId"),
                is_paired_session,
                companion,
            )
        {
            return answer;
        }
        let selected_task = match &existing {
            Some(_) => match requested_task_bot(&store, bot_id, body.get("threadId")) {
                Ok(task_bot) => Some(task_bot),
                Err(answer) => return answer,
            },
            None => None,
        };
        let before_visibility = existing
            .as_ref()
            .and_then(|bot| bot.get("visibility"))
            .cloned();
        if let Some(req_avail) = body.get("requireAvailableModel")
            && !req_avail.is_boolean()
        {
            return refuse(400, "requireAvailableModel must be true or false");
        }
        if let Some(keep) = body.get("keepThreadModels") {
            let Some(keep_bool) = keep.as_bool() else {
                return refuse(400, "keepThreadModels must be true or false");
            };
            if keep_bool && raw_selection.is_none() {
                return refuse(400, "keepThreadModels goes with modelSelection");
            }
        }
        let keep_thread_models = body.get("keepThreadModels") == Some(&Value::Bool(true));
        let moved_task = selected_task.as_ref().and_then(|sel| {
            let tid = get_str(sel, "threadId").unwrap_or("");
            let task_has_own_model = store
                .task_by_thread(bot_id, tid)
                .and_then(|t| get(t, "modelSelection"))
                .is_some();
            if keep_thread_models && task_has_own_model {
                None
            } else {
                Some(sel.clone())
            }
        });
        if existing
            .as_ref()
            .is_some_and(|b| get(b, "approvalGrant").is_some())
            && (raw_selection.is_some()
                || body.contains_key("approvalMode")
                || body.contains_key("autoApprove"))
        {
            return refuse(
                409,
                "wait for the approval-level change to finish before changing this setting",
            );
        }
        let require_available_model = body.get("requireAvailableModel") == Some(&Value::Bool(true));
        if require_available_model && raw_selection.is_none() {
            return refuse(400, "requireAvailableModel requires modelSelection");
        }
        let normalized_selection: Option<Obj> = if let Some(raw_sel) = raw_selection {
            let current_ctx = moved_task.as_ref().and_then(|mt| {
                let sel = mt.get("modelSelection")?.as_object()?;
                let tid = get_str(mt, "threadId").unwrap_or("");
                Some((sel, store.thread_busy(bot_id, tid)))
            });
            match checked_model_selection(self, raw_sel, current_ctx, require_available_model) {
                ModelCheckResult::Ok(sel) => Some(sel),
                ModelCheckResult::Refuse(answer) => return answer,
                ModelCheckResult::NotPorted(reason) => return Answer::NotPorted(reason),
            }
        } else {
            None
        };
        let profile = match parse_profile_patch(body) {
            Ok(profile) => profile,
            Err(error) => return refuse(400, &error),
        };
        if let Some(url) = get_str(&profile, "avatarUrl").filter(|s| !s.is_empty())
            && !self.stored_avatar_exists(url)
        {
            return refuse(400, "avatarUrl must reference an existing stored image");
        }
        let mut patch = profile.clone();
        // `section`: None = omitted, Some(None) = clear, Some(Some(s)) = set.
        let section_change: Option<Option<String>> = match body.get("section") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) => {
                let trimmed = trim(s);
                if trimmed.is_empty() {
                    Some(None)
                } else if utf16_len(trimmed) > 60 {
                    return refuse(400, "section must be at most 60 characters");
                } else {
                    Some(Some(trimmed.to_owned()))
                }
            }
            Some(_) => return refuse(400, "section must be a string"),
        };
        for key in [
            "unread",
            "cloudBackend",
            "color",
            "mascotExpression",
            "mascotBody",
            "pinned",
            "hidden",
            "sidebarHidden",
            "welcomed",
        ] {
            if let Some(value) = body.get(key) {
                patch.insert(key.to_owned(), value.clone());
            }
        }
        // null demotes MausBot to a regular bot, and its Show switch goes with the mark.
        if body.get("defaultBot") == Some(&Value::Null) && is_default {
            patch.insert("defaultBot".into(), undefined());
            patch.insert("sidebarHidden".into(), undefined());
        }
        let computer_specified = body.contains_key("computer");
        let mut requested_computer = existing
            .as_ref()
            .and_then(|bot| get_str(bot, "computer"))
            .map(str::to_owned);
        if let Some(computer) = body.get("computer") {
            match computer {
                Value::Null => {
                    requested_computer = None;
                    patch.insert("computer".into(), undefined());
                }
                Value::String(place)
                    if ["cloud", "vm", "local", "browser", "off"].contains(&place.as_str()) =>
                {
                    requested_computer = Some(place.clone());
                    patch.insert("computer".into(), Value::String(place.clone()));
                }
                _ => {
                    return refuse(
                        400,
                        "computer must be null (Auto), cloud, vm, local, browser, or off",
                    );
                }
            }
        }
        if let Some(sel) = &normalized_selection {
            patch.insert("modelSelection".into(), Value::Object(sel.clone()));
        }
        if let Some(pinned) = body.get("pinnedMessageId") {
            match pinned {
                Value::Null => patch.insert("pinnedMessageId".into(), undefined()),
                Value::String(id) if id.is_empty() => {
                    patch.insert("pinnedMessageId".into(), undefined())
                }
                Value::String(id) if is_id(id) => patch.insert("pinnedMessageId".into(), json!(id)),
                _ => return refuse(400, "pinnedMessageId must be a message id"),
            };
        }
        if let Some(choice) = body.get("mainThreadChoice") {
            let chosen = choice.as_str().filter(|thread_id| {
                store.task_by_thread(bot_id, thread_id).is_some_and(|task| {
                    !truthy(get(task, "routineRunId")) && get(task, "archivedAt").is_none()
                })
            });
            match (choice, chosen) {
                (Value::Null, _) => patch.insert("mainThreadChoice".into(), undefined()),
                (_, Some(thread_id)) => patch.insert("mainThreadChoice".into(), json!(thread_id)),
                _ => {
                    return refuse(
                        400,
                        "mainThreadChoice must be one of this bot's conversations",
                    );
                }
            };
        }
        if let Some(sec) = &section_change {
            patch.insert(
                "section".into(),
                sec.clone().map_or_else(undefined, Value::String),
            );
        }
        if body.get("chiefOfStaff") == Some(&Value::Bool(false)) {
            patch.insert("chiefOfStaff".into(), Value::Bool(false));
        }
        if let Some(raw_outbound) = body.get("outbound") {
            let Some(policy) = normalize_outbound_policy(raw_outbound) else {
                return refuse(400, "outbound must be { policy: ask | allow }");
            };
            patch.insert("outbound".into(), policy);
        }
        for (field, err) in [
            ("composio", "composio must be true or false"),
            ("voiceNotes", "voiceNotes must be true or false"),
        ] {
            if let Some(val) = body.get(field) {
                if !val.is_boolean() {
                    return refuse(400, err);
                }
                patch.insert(field.to_owned(), val.clone());
            }
        }
        if let Some(v) = body.get("voiceNoteEveryReply") {
            if !v.is_null() && !v.is_boolean() {
                return refuse(400, "voiceNoteEveryReply must be true, false or null");
            }
            patch.insert(
                "voiceNoteEveryReply".into(),
                if v.is_null() { undefined() } else { v.clone() },
            );
        }
        if let Some(lv) = body.get("liveVoice") {
            if lv.is_null() || lv.as_str() == Some("") {
                patch.insert("liveVoice".into(), undefined());
            } else if is_bot_live_voice(lv) {
                patch.insert("liveVoice".into(), lv.clone());
            } else {
                return refuse(
                    400,
                    "liveVoice must be a GPT-Live or Gemini Live voice, or empty",
                );
            }
        }
        if let Some(val) = body.get("xResearch") {
            if !val.is_boolean() {
                return refuse(400, "xResearch must be true or false");
            }
            patch.insert("xResearch".into(), val.clone());
        }
        if let Some(val) = body.get("teamFilesEdit") {
            let Some(flag) = val.as_bool() else {
                return refuse(400, "teamFilesEdit must be true or false");
            };
            patch.insert(
                "teamFilesEdit".into(),
                if flag { Value::Bool(true) } else { undefined() },
            );
        }
        if let Some(raw_tools_off) = body.get("toolsOff") {
            let parsed = if raw_tools_off.is_null() {
                Some(Vec::new())
            } else {
                parse_tools_off(raw_tools_off)
            };
            let Some(groups) = parsed else {
                return refuse(
                    400,
                    &format!(
                        "toolsOff must be a list of {}",
                        crate::prompt::TOOL_GROUPS.join(", ")
                    ),
                );
            };
            patch.insert(
                "toolsOff".into(),
                if groups.is_empty() {
                    undefined()
                } else {
                    json!(groups)
                },
            );
        }
        if let Some(memory_enabled) = body.get("memoryEnabled") {
            let Some(flag) = memory_enabled.as_bool() else {
                return refuse(400, "memoryEnabled must be true or false");
            };
            if let Some(existing_bot) = &existing {
                let current_enabled =
                    get(existing_bot, "memoryEnabled").and_then(Value::as_bool) != Some(false);
                if crate::memory_upkeep::runtime::bot_is_busy(&store, bot_id)
                    && flag != current_enabled
                {
                    return refuse(
                        409,
                        "stop this bot's turn before changing its memory setting",
                    );
                }
            }
            patch.insert("memoryEnabled".into(), Value::Bool(flag));
        }
        if let Some(val) = body.get("parkDirectMessages") {
            if !val.is_boolean() {
                return refuse(400, "parkDirectMessages must be true or false");
            }
            patch.insert("parkDirectMessages".into(), val.clone());
        }
        if let Some(memory_upkeep) = body.get("memoryUpkeep") {
            let Some(flag) = memory_upkeep.as_bool() else {
                return refuse(400, "memoryUpkeep must be true or false");
            };
            patch.insert("memoryUpkeep".into(), Value::Bool(flag));
        }
        if let Some(ckw) = body.get("cacheKeepWarm") {
            if !ckw.is_null() && !ckw.is_boolean() {
                return refuse(400, "cacheKeepWarm must be true, false or null");
            }
            patch.insert(
                "cacheKeepWarm".into(),
                if ckw.is_null() {
                    undefined()
                } else {
                    ckw.clone()
                },
            );
        }
        if let Some(hm) = body.get("helperModel") {
            if !hm.is_boolean() {
                return refuse(400, "helperModel must be true or false");
            }
            patch.insert("helperModel".into(), hm.clone());
        }
        if let Some(cw) = body.get("checkWork") {
            if cw.is_null() {
                patch.insert("checkWork".into(), undefined());
            } else {
                let Some(cw_obj) = cw.as_object() else {
                    return refuse(
                        400,
                        "checkWork must be null or an object with an optional checker bot id",
                    );
                };
                if cw_obj.keys().any(|k| k != "checker") {
                    return refuse(
                        400,
                        "checkWork must be null or an object with an optional checker bot id",
                    );
                }
                if let Some(checker_val) = cw_obj.get("checker") {
                    let Some(checker_id) = checker_val
                        .as_str()
                        .filter(|s| (1..=128).contains(&utf16_len(s)))
                    else {
                        return refuse(
                            400,
                            "checkWork must be null or an object with an optional checker bot id",
                        );
                    };
                    let visible = VisibleSet::new(&store.bots, viewer.clone());
                    let reachable = checker_id != bot_id
                        && store
                            .bot(checker_id)
                            .is_some_and(|other| visible.bot(other));
                    if !reachable {
                        return refuse(
                            400,
                            "checkWork.checker must be another bot here that you can reach",
                        );
                    }
                }
                patch.insert("checkWork".into(), cw.clone());
            }
        }
        if let Some(br) = body.get("browser") {
            let Some(flag) = br.as_bool() else {
                return refuse(400, "browser must be true or false");
            };
            if let Some(existing_bot) = &existing {
                let current_browser =
                    get(existing_bot, "browser").and_then(Value::as_bool) != Some(false);
                if truthy(get(existing_bot, "busy")) && flag != current_browser {
                    return refuse(
                        409,
                        "stop this bot's turn before changing its browser access",
                    );
                }
            }
            patch.insert("browser".into(), Value::Bool(flag));
        }
        if let Some(rbs) = body.get("recordBrowserSteps") {
            if !rbs.is_boolean() {
                return refuse(400, "recordBrowserSteps must be true or false");
            }
            patch.insert("recordBrowserSteps".into(), rbs.clone());
        }
        if let Some(cb) = body.get("cloudBackend")
            && !cb.as_str().is_some_and(|s| matches!(s, "box" | "vps"))
        {
            return refuse(400, "cloudBackend must be box or vps");
        }
        if let Some(asv) = body.get("autoStartVps") {
            if !asv.is_boolean() {
                return refuse(400, "autoStartVps must be true or false");
            }
            patch.insert("autoStartVps".into(), asv.clone());
        }
        if body.contains_key("cloudBackend")
            && existing.as_ref().is_some_and(|b| truthy(get(b, "busy")))
        {
            return refuse(
                409,
                "stop the active turn before changing the cloud backend",
            );
        }
        if let Some(cos) = body.get("chiefOfStaff")
            && !cos.is_boolean()
        {
            return refuse(400, "chiefOfStaff must be true or false");
        }
        if body.contains_key("cloudBackend")
            && existing.as_ref().is_some_and(|b| truthy(get(b, "busy")))
        {
            return refuse(
                409,
                "stop the active turn before changing the cloud backend",
            );
        }
        if let Some(raw_cwd) = body.get("cwd") {
            match validate_bot_cwd(raw_cwd) {
                Ok(cwd) => {
                    patch.insert("cwd".into(), cwd.map_or_else(undefined, Value::String));
                }
                Err(error) => return refuse(400, &error),
            }
        }
        if hides
            && existing
                .as_ref()
                .is_some_and(|bot| truthy(get(bot, "chiefOfStaff")))
            && body.get("chiefOfStaff") != Some(&Value::Bool(false))
        {
            return refuse(400, "choose another Chief of Staff before hiding this bot");
        }
        if let Some(aa) = body.get("autoApprove")
            && !aa.is_boolean()
        {
            return refuse(400, "autoApprove must be true or false");
        }
        let current_approval_val = approval_mode_for(existing.as_ref().unwrap_or(&Obj::new()));
        let current_approval = current_approval_val.as_str().unwrap_or("ask");
        let requested_approval: &str = if let Some(raw_mode) = body.get("approvalMode") {
            let Some(m) = is_approval_mode(raw_mode) else {
                return refuse(400, "approvalMode must be ask, auto, full, or custom");
            };
            m
        } else if let Some(aa) = body.get("autoApprove").and_then(Value::as_bool) {
            if aa { "auto" } else { "ask" }
        } else {
            current_approval
        };
        if body.contains_key("approvalMode") || body.contains_key("autoApprove") {
            patch.insert("approvalMode".into(), json!(requested_approval));
            patch.insert(
                "autoApprove".into(),
                Value::Bool(requested_approval == "auto"),
            );
        }
        let target_selection = normalized_selection.as_ref().or_else(|| {
            existing
                .as_ref()
                .and_then(|b| b.get("modelSelection"))
                .and_then(Value::as_object)
        });
        if let (Some(sel), Some(mt)) = (&normalized_selection, &moved_task) {
            let mode_val = approval_mode_for(mt);
            let mode_str = mode_val.as_str().unwrap_or("ask");
            if mode_str == "custom" {
                let supported = supports_approval_mode_for_engine(self, sel, mode_str);
                if supported == Some(false) {
                    return refuse(
                        400,
                        "Choose Ask for the selected thread before changing providers with elevated permissions",
                    );
                }
            }
        }
        if requested_approval == "custom"
            && (body.contains_key("approvalMode") || normalized_selection.is_some())
        {
            let supported = target_selection
                .and_then(|sel| supports_approval_mode_for_engine(self, sel, requested_approval));
            if supported != Some(true) {
                return refuse(
                    400,
                    "This provider does not support the selected approval level, or changing providers requires choosing Ask first",
                );
            }
        }
        let requires_private_transition = (requested_approval == "custom"
            && current_approval != "custom")
            || (current_approval == "custom" && requested_approval != "custom");
        if requires_private_transition {
            return refuse(
                403,
                "This approval-level change can only be made from the packaged desktop app",
            );
        }
        if let Some(apply_all) = body.get("applyToAllThreads") {
            let Some(flag) = apply_all.as_bool() else {
                return refuse(400, "applyToAllThreads must be true or false");
            };
            if flag && (!body.contains_key("approvalMode") || requested_approval == "custom") {
                return refuse(
                    400,
                    "applyToAllThreads goes with an approvalMode other than custom",
                );
            }
        }
        let apply_to_all_threads = body.get("applyToAllThreads") == Some(&Value::Bool(true));
        if apply_to_all_threads && let Some(existing_bot) = &existing {
            let tasks = existing_bot
                .get("tasks")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            for task_val in tasks {
                let Some(task) = task_val.as_object() else {
                    continue;
                };
                let tid = get_str(task, "threadId").unwrap_or("");
                if let Some(projected) = store.project_bot_for_task(bot_id, tid)
                    && approval_mode_for(&projected) == json!("custom")
                {
                    return refuse(
                        403,
                        "A thread on Custom approval can only leave it from the packaged desktop app",
                    );
                }
                let task_sel = task
                    .get("modelSelection")
                    .and_then(Value::as_object)
                    .or(target_selection);
                if let Some(sel) = task_sel {
                    match supports_approval_mode_for_engine(self, sel, requested_approval) {
                        Some(true) => {}
                        Some(false) => {
                            return refuse(
                                400,
                                "Every thread's provider must support this approval level",
                            );
                        }
                        None => {
                            return Answer::NotPorted(
                                "checking approval-mode support for non-claudeAgent thread engine"
                                    .to_owned(),
                            );
                        }
                    }
                }
            }
        }
        let wants_computer = if computer_specified {
            requested_computer.as_deref()
        } else {
            existing.as_ref().and_then(|bot| get_str(bot, "computer"))
        };
        let wants_auto = requested_approval == "auto";
        let already_granted = existing
            .as_ref()
            .is_some_and(|bot| get_str(bot, "computer") == Some("local"))
            && current_approval == "auto"
            && (!apply_to_all_threads
                || existing
                    .as_ref()
                    .and_then(|b| b.get("tasks"))
                    .and_then(Value::as_array)
                    .is_none_or(|tasks| {
                        tasks.iter().filter_map(Value::as_object).all(|task| {
                            let tid = get_str(task, "threadId").unwrap_or("");
                            store
                                .project_bot_for_task(bot_id, tid)
                                .is_some_and(|p| approval_mode_for(&p) == json!("auto"))
                        })
                    }));
        if wants_computer == Some("local")
            && wants_auto
            && !already_granted
            && body.get("acknowledgeLocalAuto") != Some(&Value::Bool(true))
        {
            return refuse(
                400,
                "Auto mode on this computer requires confirming the warning first (acknowledgeLocalAuto)",
            );
        }
        let mut parsed_managed_sections: Option<Vec<String>> = None;
        if let Some(raw_managed) = body.get("managedSections") {
            let Some(arr) = raw_managed.as_array() else {
                return refuse(
                    400,
                    "managedSections must be a list of up to 100 department names (60 characters each)",
                );
            };
            if arr.len() > 100 {
                return refuse(
                    400,
                    "managedSections must be a list of up to 100 department names (60 characters each)",
                );
            }
            let mut deduped = Vec::new();
            let mut seen = HashSet::new();
            for item in arr {
                let Some(s) = item.as_str() else {
                    return refuse(
                        400,
                        "managedSections must be a list of up to 100 department names (60 characters each)",
                    );
                };
                let trimmed = trim(s);
                if utf16_len(trimmed) > 60 {
                    return refuse(
                        400,
                        "managedSections must be a list of up to 100 department names (60 characters each)",
                    );
                }
                if seen.insert(trimmed.to_owned()) {
                    deduped.push(trimmed.to_owned());
                }
            }
            let existing_managed: HashSet<&str> = existing
                .as_ref()
                .and_then(|b| b.get("managedSections"))
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let new_sections: Vec<&String> = deduped
                .iter()
                .filter(|s| !existing_managed.contains(s.as_str()))
                .collect();
            let known_sections = store.sections();
            if new_sections
                .iter()
                .any(|s| !s.is_empty() && !known_sections.iter().any(|k| k == *s))
            {
                return user_error_answer(
                    400,
                    "serverError.department.createFirst",
                    "Create the named department before making a Chief responsible for it"
                        .to_owned(),
                    None,
                );
            }
            let will_be_chief = body.get("chiefOfStaff") == Some(&Value::Bool(true))
                || (existing
                    .as_ref()
                    .is_some_and(|b| truthy(get(b, "chiefOfStaff")))
                    && body.get("chiefOfStaff") != Some(&Value::Bool(false)));
            if !deduped.is_empty() && !will_be_chief {
                return user_error_answer(
                    400,
                    "serverError.department.chiefResponsibility",
                    "Only a Chief of Staff can be made responsible for additional departments"
                        .to_owned(),
                    None,
                );
            }
            if !new_sections.is_empty()
                && body.get("acknowledgePeerScope") != Some(&Value::Bool(true))
            {
                return user_error_answer(
                    400,
                    "serverError.department.confirmResponsibility",
                    "Confirm which additional departments this Chief is responsible for (acknowledgePeerScope)"
                        .to_owned(),
                    None,
                );
            }
            patch.insert("managedSections".into(), json!(deduped));
            parsed_managed_sections = Some(deduped);
        }
        if body.get("chiefOfStaff") == Some(&Value::Bool(false)) {
            patch.insert("managedSections".into(), json!([]));
        }
        if let Some(raw_visibility) = body.get("visibility") {
            let parsed = match parse_visibility(raw_visibility) {
                Ok(vis) => vis,
                Err(error) => return refuse(400, &error),
            };
            let wire_vis = match parsed {
                BotVisibility::Everyone => json!("everyone"),
                BotVisibility::Admins => json!("admins"),
                BotVisibility::People(people) => json!({ "people": people }),
            };
            patch.insert("visibility".into(), wire_vis);
        }
        let mut next_always_allow: Option<Vec<String>> = None;
        if let Some(raw_allow) = body.get("alwaysAllow") {
            let Some(arr) = raw_allow.as_array() else {
                return refuse(400, "alwaysAllow must be a list of tool keys");
            };
            let mut deduped = Vec::new();
            let mut seen = HashSet::new();
            for item in arr {
                let Some(s) = item.as_str() else {
                    return refuse(400, "alwaysAllow must be a list of tool keys");
                };
                if seen.insert(s.to_owned()) {
                    deduped.push(s.to_owned());
                }
            }
            if deduped.len() > MAX_ALWAYS_ALLOW {
                return user_error_answer(
                    400,
                    "serverError.bot.alwaysAllowFull",
                    format!(
                        "This bot already always-allows {MAX_ALWAYS_ALLOW} tools. Remove one under Access in its settings, then try again."
                    ),
                    Some(json!({ "max": MAX_ALWAYS_ALLOW })),
                );
            }
            patch.insert("alwaysAllow".into(), json!(deduped));
            next_always_allow = Some(deduped);
        }

        // Loosening guard (`bot-patch.ts:607-643`).
        let mut loosened: Vec<&'static str> = Vec::new();
        if body.contains_key("outbound")
            && patch
                .get("outbound")
                .and_then(|o| o.get("policy"))
                .and_then(Value::as_str)
                == Some("allow")
            && existing
                .as_ref()
                .and_then(|b| b.get("outbound"))
                .and_then(|o| o.get("policy"))
                .and_then(Value::as_str)
                != Some("allow")
        {
            loosened.push("outbound");
        }
        if let Some(next_managed) = &parsed_managed_sections {
            let existing_managed: HashSet<&str> = existing
                .as_ref()
                .and_then(|b| b.get("managedSections"))
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if next_managed
                .iter()
                .any(|s| !existing_managed.contains(s.as_str()))
            {
                loosened.push("managedSections");
            }
        }
        let any_bot_busy = store.bots.iter().any(|b| truthy(get(b, "busy")));
        if loosened.contains(&"managedSections")
            && !is_paired_session
            && !self.desktop_managed
            && any_bot_busy
        {
            return user_error_answer(
                409,
                "serverError.department.stopBots",
                "Stop running bots before granting access to another department, or use the desktop app or a paired Full-access session."
                    .to_owned(),
                None,
            );
        }
        if let Some(sec) = &section_change
            && crate::section_context::section_context_key(
                existing.as_ref().and_then(|b| get_str(b, "section")),
            ) != crate::section_context::section_context_key(sec.as_deref())
        {
            loosened.push("section");
        }
        if let Some(next_allow) = &next_always_allow {
            let existing_allow: HashSet<&str> = existing
                .as_ref()
                .and_then(|b| b.get("alwaysAllow"))
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if next_allow
                .iter()
                .any(|k| !existing_allow.contains(k.as_str()))
            {
                loosened.push("alwaysAllow");
            }
        }
        if !loosened.is_empty()
            && !is_paired_session
            && !self.desktop_managed
            && !has_origin
            && any_bot_busy
        {
            return refuse(
                409,
                "A bot is working right now, so this change has to come from the desktop app or a paired device. Try again once every bot is idle.",
            );
        }

        let Some(existing) = existing else {
            return refuse(404, NO_SUCH_BOT);
        };

        // Leaving `computer: "local"` interrupts active direct threads of this bot.
        if get_str(&existing, "computer") == Some("local")
            && computer_specified
            && requested_computer.as_deref() != Some("local")
        {
            drop(store);
            self.interrupt_all_direct_threads(bot_id);
            store = self.store();
        }

        let chief_moved_sections = truthy(get(&existing, "chiefOfStaff"))
            && body.get("chiefOfStaff") != Some(&Value::Bool(false))
            && section_change.as_ref().is_some_and(|sec| {
                crate::section_context::section_context_key(get_str(&existing, "section"))
                    != crate::section_context::section_context_key(sec.as_deref())
            });

        if let Some(next_allow) = &next_always_allow
            && let Err(error) = store.drop_removed_grants(bot_id, next_allow)
        {
            return failed(error);
        }

        let before = profile_snapshot(&existing);
        let applied = if profile.contains_key("soul") {
            let mut runtime = patch.clone();
            for field in profile.keys() {
                runtime.shift_remove(field);
            }
            let first = if runtime.is_empty() {
                Ok(())
            } else {
                store.patch_bot(bot_id, &runtime)
            };
            first.and_then(|()| store.patch_bot_profile(bot_id, &profile))
        } else {
            store.patch_bot(bot_id, &patch)
        };
        if let Err(error) = applied {
            return failed(error);
        }
        if apply_to_all_threads
            && requested_approval != "custom"
            && let Err(error) = store.set_all_thread_approval_mode(bot_id, requested_approval)
        {
            return failed(error);
        }
        if body.get("memoryUpkeep") == Some(&Value::Bool(false))
            || body.get("memoryEnabled") == Some(&Value::Bool(false))
        {
            self.drop_bot_memory_upkeep(bot_id);
        }
        if computer_specified
            && let Some(dest) = requested_computer.as_deref()
            && let Err(error) = store.clear_auto_surface_pins(bot_id, dest)
        {
            return failed(error);
        }
        if normalized_selection.is_some()
            && let Some(mt) = &moved_task
        {
            let tid = get_str(mt, "threadId").unwrap_or("");
            let mut clear = Obj::new();
            clear.insert("modelSelection".into(), undefined());
            if let Err(error) = store.patch_task(bot_id, tid, &clear) {
                return failed(error);
            }
        }
        if body.get("chiefOfStaff") == Some(&Value::Bool(true)) || chief_moved_sections {
            match store.set_chief_of_staff_scoped(Some(bot_id), None) {
                Ok(Some(_)) => {}
                Ok(None) => return refuse(404, NO_SUCH_BOT),
                Err(error) => return failed(error),
            }
        }
        let Some(bot) = store.bot(bot_id).cloned() else {
            return refuse(404, NO_SUCH_BOT);
        };
        record_profile_change_as(
            &store.data_dir,
            bot_id,
            "user",
            "api",
            &before,
            &profile_snapshot(&bot),
        );
        let effective_visibility = |value: Option<&Value>| match value {
            None | Some(Value::Null) => json!("everyone"),
            Some(other) => other.clone(),
        };
        if patch.contains_key("visibility")
            && stringify_raw(&effective_visibility(before_visibility.as_ref()))
                != stringify_raw(&effective_visibility(bot.get("visibility")))
        {
            let sections = read_sections(&store.data_dir);
            store.broadcast(json!({ "kind": "sections", "sections": sections }));
            self.hub.audience_changed();
        }
        let visible = VisibleSet::new(&store.bots, viewer.clone());
        let wired = visible.member_bot(clean_bot_obj(&store.wire_bot(&bot, None)));
        json_answer(200, json!({ "bot": Value::Object(wired) }))
    }

    /// `DELETE /api/bots/{id}`.
    async fn delete_bot(&self, bot_id: &str, is_paired_session: bool, is_admin: bool) -> Answer {
        if is_paired_session && !is_admin {
            return refuse(403, "forbidden: this session lacks the admin scope");
        }
        let data_dir = {
            let mut store = self.store();
            let Some(bot) = store.bot(bot_id).cloned() else {
                return refuse(404, NO_SUCH_BOT);
            };
            if get(&bot, "home").is_some() {
                return Answer::NotPorted("deleting a bot that lives in another place".to_owned());
            }
            if truthy(get(&bot, "defaultBot")) {
                let name = get_str(&bot, "name").unwrap_or("");
                return refuse(
                    409,
                    &format!(
                        "{name} can't be deleted or archived. To take it off the sidebar, choose Hide in its menu, or turn off \"Show {name} in the sidebar\" in Settings → General."
                    ),
                );
            }
            if !self.plain_computers || get(&bot, "vpsAlias").is_some() {
                return Answer::NotPorted(
                    "deleting a bot where a cloud computer, a server or a Local VM may be its own"
                        .to_owned(),
                );
            }
            let working = bot
                .get("tasks")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|task| task.get("threadId").and_then(Value::as_str))
                .any(|thread_id| store.thread_busy(bot_id, thread_id));
            if working || truthy(get(&bot, "busy")) {
                return Answer::NotPorted(
                    "deleting a bot while it works (stopping its turn is not ported)".to_owned(),
                );
            }
            let cleanups = store.data_dir.join("browser-cleanups.json");
            match std::fs::read_to_string(&cleanups) {
                Ok(waiting) if waiting.trim() != "[]" => {
                    return Answer::NotPorted(
                        "deleting a bot while browser data waits to be erased (browser-cleanups.json)"
                            .to_owned(),
                    );
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return failed(format!("browser-cleanups.json could not be read: {error}"));
                }
            }
            if let Some(reason) = self.automations_removal_not_ported(bot_id) {
                return Answer::NotPorted(reason);
            }
            let thread_ids: Vec<String> = bot
                .get("tasks")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|task| task.get("threadId").and_then(Value::as_str))
                .map(str::to_owned)
                .collect();
            let data_dir = store.data_dir.clone();
            match store.delete_bot(bot_id) {
                Ok(true) => {}
                Ok(false) => return refuse(404, NO_SUCH_BOT),
                Err(error) => return failed(error),
            }
            // `tieAutomationsToBots`: the bot's webhooks and app events go with it.
            self.remove_automations_for_bot(&mut store, bot_id);
            self.memory_journal().forget_bot(bot_id);
            self.forget_bot_memory_upkeep(&data_dir, bot_id);
            let _ = self.command_allowlist().clear(bot_id);
            // `calendarCalls.removeBot(bot.id)` (`server/index.ts:9041`).
            if let Err(error) = self
                .calendar_calls()
                .remove_bot(bot_id, crate::js::now_ms() as f64)
            {
                return failed(error);
            }
            self.wake_calendar_calls();
            self.forget_paused_bot(&store, bot_id);
            for thread_id in &thread_ids {
                self.clear_queued_for_thread(thread_id);
                self.revoke_internal_capabilities_for_thread(thread_id);
            }
            if let Err(error) = crate::store::write_atomic(&cleanups, "[]") {
                eprintln!("[browser-cleanup] could not write browser-cleanups.json: {error}");
            }
            data_dir
        };
        #[cfg(unix)]
        {
            self.checkpoints.quiet(bot_id).await;
            remove_bot_checkpoints_dir(&data_dir, bot_id);
        }
        #[cfg(not(unix))]
        let _ = data_dir;
        json_answer(200, json!({ "ok": true }))
    }
}

#[cfg(unix)]
fn remove_bot_checkpoints_dir(data_dir: &std::path::Path, bot_id: &str) {
    if bot_id.is_empty()
        || bot_id == "."
        || bot_id == ".."
        || bot_id.contains('/')
        || bot_id.contains('\0')
    {
        return;
    }
    let root = data_dir.join("checkpoints");
    let Ok(root_meta) = std::fs::symlink_metadata(&root) else {
        return;
    };
    if !root_meta.is_dir() {
        return;
    }
    let target = root.join(bot_id);
    let Ok(target_meta) = std::fs::symlink_metadata(&target) else {
        return;
    };
    if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
        let _ = std::fs::remove_file(&target);
    } else {
        let _ = std::fs::remove_dir_all(&target);
    }
}
