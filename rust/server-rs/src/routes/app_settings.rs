//! App settings routes (feature F05):
//! - `GET /api/config`
//! - `PUT /api/config`, `PATCH /api/config`
//! - `GET /api/time-zone`, `PUT /api/time-zone`
//! - `PUT /api/window-prefs`
//! - `GET /api/workspace/banner`, `PUT /api/workspace/banner`, `DELETE /api/workspace/banner`
//!   (+ `405` for any other method on `/api/workspace/banner`)

use std::path::Path;

use serde_json::{Value, json};

use crate::app_config::{
    PatchFailure, TIME_ZONE_COMPUTER_OWN, WINDOW_PREFS_OWNER_ONLY, apply_config_patch,
    config_for_access, current_time_zone,
};
use crate::js::{Obj, get_bool, get_str, trim};
use crate::turn::App;
use crate::workspace_banner::{
    BANNER_MAX_BYTES, BannerRefusal, StoredBanner, banner_summary, banner_version, check_banner,
    is_valid_banner_name,
};

use super::bot_settings::{ModelCheckResult, checked_model_selection};
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, failed, json_answer, param, read_body, refuse};

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/config",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("config")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.get_config(req.is_admin)),
    },
    RouteSpec {
        label: "PUT /api/config",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("config")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.update_config(req)),
    },
    RouteSpec {
        label: "PATCH /api/config",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("config")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.update_config(req)),
    },
    RouteSpec {
        label: "GET /api/time-zone",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("time-zone")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.get_time_zone()),
    },
    RouteSpec {
        label: "PUT /api/time-zone",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("time-zone")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.put_time_zone()),
    },
    RouteSpec {
        label: "PUT /api/window-prefs",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("window-prefs")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.put_window_prefs(req)),
    },
    RouteSpec {
        label: "GET /api/workspace/banner",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("workspace"), Seg::Lit("banner")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| {
            app.get_workspace_banner(req.if_none_match.as_deref())
        }),
    },
    RouteSpec {
        label: "PUT /api/workspace/banner",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("workspace"), Seg::Lit("banner")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.put_workspace_banner(req)),
    },
    RouteSpec {
        label: "DELETE /api/workspace/banner",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("workspace"), Seg::Lit("banner")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| app.delete_workspace_banner()),
    },
    RouteSpec {
        label: "ANY /api/workspace/banner",
        method: None,
        pattern: RoutePattern::Exact(&[Seg::Lit("workspace"), Seg::Lit("banner")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| refuse(405, "Use GET, PUT or DELETE.")),
    },
];

fn banner_refusal_answer(refusal: BannerRefusal) -> Answer {
    json_answer(
        refusal.status(),
        json!({
            "error": refusal.message(),
            "refusal": refusal.as_str(),
        }),
    )
}

fn config_frame(status: &Value) -> Value {
    let mut frame = Obj::new();
    frame.insert("kind".into(), Value::from("config"));
    if let Some(map) = status.as_object() {
        for (k, v) in map {
            frame.insert(k.clone(), v.clone());
        }
    }
    Value::Object(frame)
}

impl App {
    fn current_config_status(&self) -> Result<Value, Answer> {
        let cfg_state = self.app_config();
        let voice = self.voice();
        let mut banner = self.workspace_banner();
        let current_banner = banner.current();
        let mut status = cfg_state
            .config_status(&voice, current_banner.as_ref())
            .map_err(Answer::NotPorted)?;
        self.fill_paused_into_config(&mut status);
        Ok(status)
    }

    fn broadcast_config_status(&self, status: &Value) {
        let frame = config_frame(status);
        let store = self.store();
        store.broadcast(frame);
    }

    /// `GET /api/config` (`server/routes/config.ts:136-138`).
    pub(super) fn get_config(&self, is_admin: bool) -> Answer {
        let status = match self.current_config_status() {
            Ok(status) => status,
            Err(answer) => return answer,
        };
        json_answer(200, config_for_access(status, is_admin))
    }

    /// `PUT /api/config` & `PATCH /api/config` (`server/routes/config.ts:139-715`).
    pub(super) fn update_config(&self, request: Incoming<'_>) -> Answer {
        let body = match read_body(request.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        // Pre-validate `newBotDefaults.profile.modelSelection` with `checked_model_selection`
        // (needs `self.engines`, no locks held).
        let checked_nbd_selection = if let Some(ms) = body
            .pointer("/newBotDefaults/profile/modelSelection")
            .filter(|v| !v.is_null())
        {
            match checked_model_selection(self, ms, None, false) {
                ModelCheckResult::Ok(sel) => Some(sel),
                ModelCheckResult::Refuse(answer) => return answer,
                ModelCheckResult::NotPorted(why) => return Answer::NotPorted(why),
            }
        } else {
            None
        };

        // Snapshot busy bots BEFORE acquiring config/voice locks (lock order: store before others).
        let busy_bots: Vec<(String, Option<String>, bool)> = {
            let store = self.store();
            store
                .bots
                .iter()
                .filter(|b| get_bool(b, "busy"))
                .map(|b| {
                    (
                        get_str(b, "name").unwrap_or("").to_owned(),
                        get_str(b, "browserProfile").map(str::to_owned),
                        b.get("browser").and_then(Value::as_bool) != Some(false),
                    )
                })
                .collect()
        };

        let external_secret_storage =
            param(request.query, "secretStorage").as_deref() == Some("external");

        let outcome = {
            let mut cfg_state = self.app_config();
            let mut voice = self.voice();
            match apply_config_patch(
                &mut cfg_state,
                &mut voice,
                &body,
                external_secret_storage,
                checked_nbd_selection,
                &busy_bots,
            ) {
                Ok(outcome) => outcome,
                Err(PatchFailure::Http { status, body }) => return json_answer(status, body),
                Err(PatchFailure::NotPorted(why)) => return Answer::NotPorted(why),
            }
        };

        // Sync mutable App/Store fields affected by config changes.
        let next_about_me = outcome
            .after_disk
            .pointer("/profile/aboutMe")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        self.set_about_me(next_about_me);
        let next_person_name = outcome
            .after_disk
            .pointer("/profile/name")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|name| !auth_rs::js::trim(name).is_empty());
        self.set_person_name(next_person_name.clone());
        let next_avatar_url = outcome
            .after_disk
            .pointer("/profile/avatarUrl")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|url| !url.is_empty());
        self.set_profile_avatar_url(next_avatar_url);
        // `server/index.ts:2736`: `() => sharedMembership() ? undefined : cfg.profile?.name`
        let shared_membership = {
            let cfg_state = self.app_config();
            !auth_rs::allow_list_from_config_json(&outcome.after_disk, Some(cfg_state.env()))
                .members
                .is_empty()
        };
        let next_greeting_person = if shared_membership {
            None
        } else {
            next_person_name
        };
        {
            let mut store = self.store();
            store.person = next_greeting_person;
            if outcome.clear_voice_selections {
                let _ = store.clear_voice_selections();
            }
            if let Some(ref retained) = outcome.retained_browser_profiles {
                let to_clear: Vec<String> = store
                    .bots
                    .iter()
                    .filter_map(|b| {
                        let bp = get_str(b, "browserProfile")?;
                        (bp != "guest" && !retained.contains(bp))
                            .then(|| get_str(b, "id").unwrap_or("").to_owned())
                    })
                    .filter(|id| !id.is_empty())
                    .collect();
                for bot_id in to_clear {
                    let mut p = Obj::new();
                    p.insert("browserProfile".into(), crate::js::undefined());
                    let _ = store.patch_bot(&bot_id, &p);
                }
            }
            if let Some(lang) = outcome.after_disk.get("language").and_then(Value::as_str) {
                store.update_language(lang);
            }
            if let Some(sel) = outcome
                .after_disk
                .get("defaultModelSelection")
                .and_then(Value::as_object)
                .filter(|s| {
                    s.get("instanceId").is_some_and(Value::is_string)
                        && s.get("model").is_some_and(Value::is_string)
                })
            {
                store.default_selection = sel.clone();
            }
        }

        let status = match self.current_config_status() {
            Ok(status) => status,
            Err(answer) => return answer,
        };
        self.broadcast_config_status(&status);
        json_answer(200, config_for_access(status, request.is_admin))
    }

    /// `GET /api/time-zone` (`server/routes/time-zone.ts:20`).
    pub(super) fn get_time_zone(&self) -> Answer {
        let tz = {
            let cfg_state = self.app_config();
            current_time_zone(cfg_state.env())
        };
        json_answer(200, json!({ "timeZone": tz, "adopts": false }))
    }

    /// `PUT /api/time-zone` (`server/routes/time-zone.ts:22`).
    pub(super) fn put_time_zone(&self) -> Answer {
        refuse(409, TIME_ZONE_COMPUTER_OWN)
    }

    /// `PUT /api/window-prefs` (`server/routes/app-settings.ts:30-39`).
    pub(super) fn put_window_prefs(&self, request: Incoming<'_>) -> Answer {
        if !request.is_admin {
            return refuse(403, WINDOW_PREFS_OWNER_ONLY);
        }
        let body = match read_body(request.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let mut prefs = self.window_prefs();
        if let Err(err) = prefs.report(&body) {
            return refuse(400, err);
        }
        json_answer(200, json!({ "ok": true }))
    }

    /// `GET /api/workspace/banner` (`server/routes/workspace-banner.ts:71-81`).
    pub(super) fn get_workspace_banner(&self, if_none_match: Option<&str>) -> Answer {
        let banner = {
            let mut rec = self.workspace_banner();
            rec.current()
        };
        let Some(banner) = banner else {
            return refuse(404, "This workspace has no banner picture.");
        };
        let Some((bytes, mime)) = self.attachments().read_attachment(&banner.name) else {
            return refuse(404, "This workspace has no banner picture.");
        };
        let etag = format!("\"{}\"", banner_version(&banner.name));
        let mut headers = vec![
            ("content-type".to_owned(), mime.to_owned()),
            ("cache-control".to_owned(), "private, no-cache".to_owned()),
            ("etag".to_owned(), etag.clone()),
            ("x-content-type-options".to_owned(), "nosniff".to_owned()),
            (
                "content-security-policy".to_owned(),
                "default-src 'none'".to_owned(),
            ),
        ];
        if if_none_match == Some(etag.as_str()) {
            return Answer::Bytes {
                status: 304,
                headers,
                body: Vec::new(),
            };
        }
        headers.push(("content-length".to_owned(), bytes.len().to_string()));
        Answer::Bytes {
            status: 200,
            headers,
            body: bytes,
        }
    }

    /// `PUT /api/workspace/banner` (`server/routes/workspace-banner.ts:82-95`).
    pub(super) fn put_workspace_banner(&self, request: Incoming<'_>) -> Answer {
        if let Some(raw_len) = request.content_length.as_deref()
            && let Ok(declared) = trim(raw_len).parse::<usize>()
            && declared > BANNER_MAX_BYTES
        {
            return banner_refusal_answer(BannerRefusal::Size);
        }
        if request.body_too_large || request.body.len() > BANNER_MAX_BYTES {
            return banner_refusal_answer(BannerRefusal::Size);
        }
        let checked = match check_banner(request.body) {
            Ok(checked) => checked,
            Err(refusal) => return banner_refusal_answer(refusal),
        };
        let saved = match self
            .attachments()
            .save_image_upload(&checked.bytes, checked.mime, None)
        {
            Ok(saved) => saved,
            Err(err) => return refuse(err.status, &err.message),
        };
        let name = Path::new(&saved.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_owned();
        let next = StoredBanner {
            name,
            width: checked.width,
            height: checked.height,
        };
        let before = {
            let mut rec = self.workspace_banner();
            let before = rec.current();
            if let Err(err) = rec.set(Some(next.clone())) {
                return failed(err);
            }
            before
        };
        if let Some(prev) = before
            && prev.name != next.name
            && is_valid_banner_name(&prev.name)
        {
            self.attachments().delete_attachment_by_name(&prev.name);
        }
        if let Ok(status) = self.current_config_status() {
            self.broadcast_config_status(&status);
        }
        json_answer(200, json!({ "banner": banner_summary(Some(&next)) }))
    }

    /// `DELETE /api/workspace/banner` (`server/routes/workspace-banner.ts:96-101`).
    pub(super) fn delete_workspace_banner(&self) -> Answer {
        let before = {
            let mut rec = self.workspace_banner();
            let before = rec.current();
            if let Err(err) = rec.set(None) {
                return failed(err);
            }
            before
        };
        if let Some(prev) = before
            && is_valid_banner_name(&prev.name)
        {
            self.attachments().delete_attachment_by_name(&prev.name);
        }
        if let Ok(status) = self.current_config_status() {
            self.broadcast_config_status(&status);
        }
        json_answer(200, json!({ "banner": Value::Null }))
    }
}
