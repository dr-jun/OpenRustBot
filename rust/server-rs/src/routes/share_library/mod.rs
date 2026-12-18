//! Org Library, Team Library, Share Library/Templates, and Teams Export/Import (Feature F49):
//!
//! - Org Library (`server/routes/teams.ts`, `server/org-library.ts`):
//!   - `GET /api/org-library`
//!   - `GET /api/org-library/packages/{uuid}`
//!   - `POST /api/org-library/add`
//!   - `GET /api/org-library/skills`
//!   - `POST /api/org-library/skills`
//! - Team Library (`server/routes/teams.ts`, `server/team-library.ts`):
//!   - `GET /api/team-library/catalog`
//!   - `GET /api/team-library/teams/{slug}`
//!   - `POST /api/team-library/github`
//! - Share Library & Templates (`server/routes/share.ts`, `server/share.ts`, `server/share-zip.ts`):
//!   - `GET /api/share/library`
//!   - `DELETE /api/share/library/{slug}`
//!   - `GET /api/share/github`
//!   - `POST /api/share/export`
//!   - `POST /api/share/import`
//!   - `GET /api/share/{id}`
//!   - `DELETE /api/share/{id}`
//!   - `POST /api/share/{id}/publish`
//!   - `POST /api/share/{id}/library`
//!   - `POST /api/share/{id}/publish-repo`
//!   - `POST /api/share/{id}/save`
//!   - `GET /api/share/{id}/download`
//! - Teams Export/Import (`server/routes/teams.ts`, `server/team-backup.ts`, `server/package-import.ts`):
//!   - `POST /api/teams/export`
//!   - `POST /api/teams/import`
//!
//! Explicit `501` (`Answer::NotPorted`) external/runtime boundaries (always before state mutation):
//! - `GET /api/team-library/catalog` and `GET /api/team-library/teams/{slug}` (after slug check):
//!   fetching remote team library catalog from GitHub (`raw.githubusercontent.com`).
//! - `POST /api/team-library/github` (after URL validation): fetching a GitHub team over HTTPS.
//! - `POST /api/share/import` with `{ url }` (after URL validation): fetching a GitHub template
//!   over HTTPS.
//! - `GET /api/share/github` and `POST /api/share/{id}/publish-repo` when Composio is configured:
//!   checking Composio GitHub connection status / publishing to a GitHub repository via Composio.
//! - `POST /api/teams/import` / `POST /api/share/import` when the imported backup/package/manifest
//!   would create rooms (`groups`), routines, presets, or MCP connection slots (which the Rust
//!   personal store does not keep yet).

mod backup;
mod folder;
mod import;
mod package;
mod share_host;
mod yaml;
mod zip;

use std::path::Path;

use serde_json::{Value, json};

use crate::bot_cwd::validate_bot_cwd;
use crate::js::{get_str, slice_utf16, trim, truthy, utf16_len};
use crate::turn::App;
use crate::visibility::{BotVisibility, VisibleSet, parse_visibility};

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::webhooks::no_route;
use super::{Answer, Incoming, failed, json_answer, param, read_body, read_body_limited, refuse};

use backup::{ImportBackupOutcome, MAX_TEAM_BACKUP_BYTES, create_team_backup, import_team_backup};
use folder::{
    FolderContent, SHARE_FOLDER_MAX_BYTES, ShareFolder, ShareFolderFiles, read_folder_from_disk,
    read_share_folder,
};
use import::{
    ImportOptions, ImportOutcome, add_template, import_package_document, import_team_manifest,
};
use package::{is_bot_package, parse_package_document, parse_team_manifest};
use share_host::{
    ExportTarget, ShareError, delete_template, export_template, get_template, is_hex16,
    lookup_record, preview_folder, publish_template, save_template_to, template_files,
    validate_github_template_url, validate_repo_target, validate_team_library_github_url,
};
use zip::zip_folder;

/// `readBody(req, SHARE_FOLDER_MAX_BYTES * 2)` (`server/routes/share.ts:226`).
pub const SHARE_IMPORT_BODY_LIMIT_BYTES: usize = SHARE_FOLDER_MAX_BYTES * 2;
/// `readBody(req, 8 * 1024 * 1024)` (`server/routes/teams.ts:57`).
pub const TEAMS_EXPORT_BODY_LIMIT_BYTES: usize = 8 * 1024 * 1024;
/// `readBody(req, MAX_TEAM_BACKUP_BYTES)` (`server/routes/teams.ts:178`).
pub const TEAMS_IMPORT_BODY_LIMIT_BYTES: usize = MAX_TEAM_BACKUP_BYTES;

const NO_LIBRARY: &str = "A team's own templates are on a Team Cloud.";
const NOT_LISTED: &str = "This package is not in your organization's library.";
const CONNECT_GITHUB: &str = "Connect GitHub in Apps first.";

pub(super) const ROUTES: &[RouteSpec] = &[
    // ---- Org Library ----
    RouteSpec {
        label: "GET /api/org-library",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("org-library")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| {
            json_answer(200, json!({ "organization": null, "packages": [] }))
        }),
    },
    RouteSpec {
        label: "GET /api/org-library/packages/{uuid}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("org-library"),
            Seg::Lit("packages"),
            Seg::Any(36),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, req, p| get_org_library_package(&req, p[0])),
    },
    RouteSpec {
        label: "POST /api/org-library/add",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("org-library"), Seg::Lit("add")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, req, _| post_org_library_add(&req)),
    },
    RouteSpec {
        label: "GET /api/org-library/skills",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("org-library"), Seg::Lit("skills")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| {
            json_answer(200, json!({ "organization": null, "skills": [] }))
        }),
    },
    RouteSpec {
        label: "POST /api/org-library/skills",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("org-library"), Seg::Lit("skills")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, req, _| post_org_library_skills(&req)),
    },
    // ---- Team Library ----
    RouteSpec {
        label: "GET /api/team-library/catalog",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-library"), Seg::Lit("catalog")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| {
            Answer::NotPorted("fetching remote team library catalog from GitHub (F49)".to_owned())
        }),
    },
    RouteSpec {
        label: "GET /api/team-library/teams/{slug}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-library"), Seg::Lit("teams"), Seg::Slug]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, req, p| get_team_library_team(&req, p[0])),
    },
    RouteSpec {
        label: "POST /api/team-library/github",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-library"), Seg::Lit("github")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, req, _| post_team_library_github(&req)),
    },
    // ---- Share Library & Templates (static segments before dynamic `{id}`) ----
    RouteSpec {
        label: "GET /api/share/library",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("share"), Seg::Lit("library")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, _, _| refuse(404, NO_LIBRARY)),
    },
    RouteSpec {
        label: "DELETE /api/share/library/{slug}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("share"), Seg::Lit("library"), Seg::Any(48)]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_, req, p| delete_share_library(&req, p[0])),
    },
    RouteSpec {
        label: "GET /api/share/github",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("share"), Seg::Lit("github")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _, _| get_share_github(app)),
    },
    RouteSpec {
        label: "POST /api/share/export",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("share"), Seg::Lit("export")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| post_share_export(app, &req)),
    },
    RouteSpec {
        label: "POST /api/share/import",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("share"), Seg::Lit("import")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| post_share_import(app, &req)),
    },
    RouteSpec {
        label: "GET /api/share/{id}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("share"), Seg::Any(16)]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| get_share_id(app, &req, p[0])),
    },
    RouteSpec {
        label: "DELETE /api/share/{id}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("share"), Seg::Any(16)]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| delete_share_id(app, &req, p[0])),
    },
    RouteSpec {
        label: "POST /api/share/{id}/publish",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("share"), Seg::Any(16), Seg::Lit("publish")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| post_share_id_publish(app, &req, p[0])),
    },
    RouteSpec {
        label: "POST /api/share/{id}/library",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("share"), Seg::Any(16), Seg::Lit("library")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| post_share_id_library(app, &req, p[0])),
    },
    RouteSpec {
        label: "POST /api/share/{id}/publish-repo",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("share"), Seg::Any(16), Seg::Lit("publish-repo")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| post_share_id_publish_repo(app, &req, p[0])),
    },
    RouteSpec {
        label: "POST /api/share/{id}/save",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("share"), Seg::Any(16), Seg::Lit("save")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| post_share_id_save(app, &req, p[0])),
    },
    RouteSpec {
        label: "GET /api/share/{id}/download",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("share"), Seg::Any(16), Seg::Lit("download")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, p| get_share_id_download(app, &req, p[0])),
    },
    // ---- Teams Export / Import ----
    RouteSpec {
        label: "POST /api/teams/export",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("teams"), Seg::Lit("export")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| post_teams_export(app, &req)),
    },
    RouteSpec {
        label: "POST /api/teams/import",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("teams"), Seg::Lit("import")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| post_teams_import(app, &req)),
    },
];

// ---- Segment validators ---------------------------------------------------------------------

fn is_uuid36(s: &str) -> bool {
    s.len() == 36
        && s.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
}

fn is_hex32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_library_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && s.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_team_slug(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

// ---- Org Library handlers -------------------------------------------------------------------

fn get_org_library_package(req: &Incoming<'_>, uuid: &str) -> Answer {
    if !is_uuid36(uuid) {
        return no_route(req);
    }
    json_answer(404, json!({ "error": NOT_LISTED, "code": "not_listed" }))
}

fn post_org_library_add(req: &Incoming<'_>) -> Answer {
    let body = match read_body(req.body_slice()) {
        Ok(v) => v,
        Err(ans) => return ans,
    };
    let valid_id = body
        .get("packageId")
        .and_then(Value::as_str)
        .is_some_and(is_uuid36);
    if !valid_id {
        return refuse(400, "Choose a package from your organization's library.");
    }
    json_answer(404, json!({ "error": NOT_LISTED, "code": "not_listed" }))
}

fn post_org_library_skills(req: &Incoming<'_>) -> Answer {
    let body = match read_body(req.body_slice()) {
        Ok(v) => v,
        Err(ans) => return ans,
    };
    let valid = body.as_object().is_some_and(|obj| {
        let bot_ok = obj
            .get("botId")
            .and_then(Value::as_str)
            .is_some_and(|s| (1..=128).contains(&utf16_len(s)));
        let install_ok = obj
            .get("installId")
            .and_then(Value::as_str)
            .is_some_and(is_hex32);
        let name_ok = obj
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|s| (1..=64).contains(&utf16_len(s)));
        bot_ok && install_ok && name_ok
    });
    if !valid {
        return refuse(
            400,
            "Choose a bot and a skill from your organization's library.",
        );
    }
    json_answer(404, json!({ "error": NOT_LISTED, "code": "not_listed" }))
}

// ---- Team Library handlers ------------------------------------------------------------------

fn get_team_library_team(req: &Incoming<'_>, slug: &str) -> Answer {
    if !is_team_slug(slug) {
        return no_route(req);
    }
    Answer::NotPorted("fetching remote team library catalog from GitHub (F49)".to_owned())
}

fn post_team_library_github(req: &Incoming<'_>) -> Answer {
    let body = match read_body(req.body_slice()) {
        Ok(v) => v,
        Err(ans) => return ans,
    };
    let Some(raw_url) = body.get("url").and_then(Value::as_str) else {
        return refuse(400, "A GitHub URL is required");
    };
    if trim(raw_url).is_empty() {
        return refuse(400, "A GitHub URL is required");
    }
    if let Err(err) = validate_team_library_github_url(raw_url) {
        return refuse(400, &err);
    }
    Answer::NotPorted("fetching a GitHub team over HTTPS (F49)".to_owned())
}

// ---- Share Library & Template handlers ------------------------------------------------------

fn delete_share_library(req: &Incoming<'_>, slug: &str) -> Answer {
    if !is_library_slug(slug) {
        return no_route(req);
    }
    refuse(404, NO_LIBRARY)
}

fn is_composio_configured(app: &App) -> bool {
    let voice = app.voice();
    let cfg = app.app_config();
    cfg.composio_configured(&voice)
}

fn get_share_github(app: &App) -> Answer {
    if is_composio_configured(app) {
        return Answer::NotPorted(
            "checking Composio GitHub connection status via external API (F49)".to_owned(),
        );
    }
    json_answer(
        200,
        json!({
            "connected": false,
            "reason": "not_connected",
            "error": CONNECT_GITHUB,
        }),
    )
}

fn share_error_answer(err: ShareError) -> Answer {
    refuse(err.status, &err.message)
}

fn post_share_export(app: &App, req: &Incoming<'_>) -> Answer {
    let body = match read_body(req.body_slice()) {
        Ok(v) => v,
        Err(ans) => return ans,
    };
    let visible_bots = {
        let store = app.store();
        let visible = VisibleSet::new(&store.bots, req.viewer.clone());
        store
            .bots
            .iter()
            .filter(|b| visible.bot(b))
            .cloned()
            .collect::<Vec<_>>()
    };

    if let Some(bot_id) = body.get("botId").and_then(Value::as_str) {
        let Some(bot) = visible_bots
            .into_iter()
            .find(|b| get_str(b, "id") == Some(bot_id) && !truthy(b.get("hidden")))
        else {
            return refuse(404, "That bot no longer exists.");
        };
        return match export_template(app, ExportTarget::Bot { bot }) {
            Ok(card) => json_answer(201, card),
            Err(err) => share_error_answer(err),
        };
    }

    let Some(dept) = body.get("department").and_then(Value::as_str) else {
        return refuse(400, "Choose a department to share.");
    };
    let section = trim(dept);
    if section.is_empty() {
        return refuse(400, "Choose a department to share.");
    }
    match export_template(
        app,
        ExportTarget::Department {
            section,
            bots: visible_bots,
        },
    ) {
        Ok(card) => json_answer(201, card),
        Err(err) => share_error_answer(err),
    }
}

enum ParsedImportSource {
    Library,
    Url(String),
    Path(String),
    Files(ShareFolderFiles),
}

fn parse_import_source(body: &Value) -> Result<ParsedImportSource, &'static str> {
    let Some(obj) = body.as_object() else {
        return Err("Paste a GitHub link or choose a folder.");
    };
    let given: Vec<&str> = ["url", "path", "files", "library"]
        .into_iter()
        .filter(|k| obj.contains_key(*k))
        .collect();
    if given.len() != 1 {
        return Err("Paste a GitHub link or choose a folder.");
    }
    if let Some(lib_val) = obj.get("library") {
        if lib_val.as_str().is_some_and(is_library_slug) {
            return Ok(ParsedImportSource::Library);
        }
        return Err("Choose a template from the team's library.");
    }
    if let Some(url_str) = obj.get("url").and_then(Value::as_str) {
        let trimmed = trim(url_str);
        if trimmed.is_empty() {
            return Err("Paste a GitHub link or choose a folder.");
        }
        return Ok(ParsedImportSource::Url(slice_utf16(trimmed, 0, 2_000)));
    }
    if let Some(path_str) = obj.get("path").and_then(Value::as_str) {
        if Path::new(path_str).is_absolute() {
            return Ok(ParsedImportSource::Path(path_str.to_owned()));
        }
        return Err("Choose a folder on this computer.");
    }
    let Some(files_obj) = obj.get("files").and_then(Value::as_object) else {
        return Err("Paste a GitHub link or choose a folder.");
    };
    let max_chars = (SHARE_FOLDER_MAX_BYTES as f64 * 1.4) as usize;
    let mut total = 0usize;
    let mut out = Vec::with_capacity(files_obj.len());
    for (path, val) in files_obj {
        let Some(text) = val.as_str() else {
            return Err("This folder couldn't be read.");
        };
        total = total.saturating_add(utf16_len(text));
        if total > max_chars {
            return Err("This folder is larger than 4 MB.");
        }
        out.push((path.clone(), FolderContent::Text(text.to_owned())));
    }
    Ok(ParsedImportSource::Files(out))
}

fn post_share_import(app: &App, req: &Incoming<'_>) -> Answer {
    let body = match read_body_limited(req.body_slice(), SHARE_IMPORT_BODY_LIMIT_BYTES) {
        Ok(v) => v,
        Err(ans) => return ans,
    };
    let source = match parse_import_source(&body) {
        Ok(s) => s,
        Err(msg) => return refuse(400, msg),
    };
    let folder: ShareFolder = match source {
        ParsedImportSource::Library => return refuse(404, NO_LIBRARY),
        ParsedImportSource::Url(url) => {
            if let Err(err) = validate_github_template_url(&url) {
                return share_error_answer(err);
            }
            return Answer::NotPorted("fetching a GitHub template over HTTPS (F49)".to_owned());
        }
        ParsedImportSource::Path(path) => {
            let disk = match read_folder_from_disk(&path) {
                Ok(f) => f,
                Err(e) => return refuse(e.status, &e.message),
            };
            match read_share_folder(&disk) {
                Ok(f) => f,
                Err(e) => return refuse(e.status(), &e.message),
            }
        }
        ParsedImportSource::Files(files) => match read_share_folder(&files) {
            Ok(f) => f,
            Err(e) => return refuse(e.status(), &e.message),
        },
    };

    if param(req.query, "preview").as_deref() == Some("1") {
        return match preview_folder(&folder) {
            Ok(details) => json_answer(200, json!({ "details": details })),
            Err(err) => share_error_answer(err),
        };
    }

    let mut store = app.store();
    match add_template(app, &mut store, &folder) {
        Ok(reply) => json_answer(201, reply),
        Err(ImportOutcome::Error {
            status, message, ..
        }) => refuse(status, &message),
        Err(ImportOutcome::NotPorted(reason)) => Answer::NotPorted(reason),
        Err(ImportOutcome::Ok(_)) => failed("unexpected import outcome".to_owned()),
    }
}

fn may_open(app: &App, req: &Incoming<'_>, id: &str) -> bool {
    let Some(record) = lookup_record(app.data_dir(), id) else {
        return false;
    };
    let Some(ref bot_id) = record.bot_id else {
        return true;
    };
    let store = app.store();
    let visible = VisibleSet::new(&store.bots, req.viewer.clone());
    store
        .bots
        .iter()
        .any(|b| get_str(b, "id") == Some(bot_id.as_str()) && visible.bot(b))
}

fn get_share_id(app: &App, req: &Incoming<'_>, id: &str) -> Answer {
    if !is_hex16(id) {
        return no_route(req);
    }
    if !may_open(app, req, id) {
        return refuse(404, "This template was deleted.");
    }
    match get_template(app, id) {
        Ok(val) => json_answer(200, val),
        Err(err) => share_error_answer(err),
    }
}

fn delete_share_id(app: &App, req: &Incoming<'_>, id: &str) -> Answer {
    if !is_hex16(id) {
        return no_route(req);
    }
    if !may_open(app, req, id) {
        return refuse(404, "This template was deleted.");
    }
    match delete_template(app, id) {
        Ok(()) => json_answer(200, json!({ "ok": true })),
        Err(err) => share_error_answer(err),
    }
}

fn post_share_id_publish(app: &App, req: &Incoming<'_>, id: &str) -> Answer {
    if !is_hex16(id) {
        return no_route(req);
    }
    if !may_open(app, req, id) {
        return refuse(404, "This template was deleted.");
    }
    match publish_template(app, id) {
        Ok(card) => json_answer(200, card),
        Err(err) => share_error_answer(err),
    }
}

fn post_share_id_library(app: &App, req: &Incoming<'_>, id: &str) -> Answer {
    if !is_hex16(id) {
        return no_route(req);
    }
    if !may_open(app, req, id) {
        return refuse(404, "This template was deleted.");
    }
    refuse(404, NO_LIBRARY)
}

fn post_share_id_publish_repo(app: &App, req: &Incoming<'_>, id: &str) -> Answer {
    if !is_hex16(id) {
        return no_route(req);
    }
    if !may_open(app, req, id) {
        return refuse(404, "This template was deleted.");
    }
    let body = match read_body(req.body_slice()) {
        Ok(v) => v,
        Err(ans) => return ans,
    };
    if let Err(msg) = validate_repo_target(&body) {
        return refuse(400, msg);
    }
    if !is_composio_configured(app) {
        return json_answer(
            409,
            json!({ "error": CONNECT_GITHUB, "code": "github_not_connected" }),
        );
    }
    Answer::NotPorted("publishing a template to a GitHub repository via Composio (F49)".to_owned())
}

fn post_share_id_save(app: &App, req: &Incoming<'_>, id: &str) -> Answer {
    if !is_hex16(id) {
        return no_route(req);
    }
    if !may_open(app, req, id) {
        return refuse(404, "This template was deleted.");
    }
    let body = match read_body(req.body_slice()) {
        Ok(v) => v,
        Err(ans) => return ans,
    };
    let Some(target) = body.get("path").and_then(Value::as_str) else {
        return refuse(400, "Choose a folder to save the template in.");
    };
    match save_template_to(app, id, target) {
        Ok(saved_path) => json_answer(200, json!({ "path": saved_path })),
        Err(err) => share_error_answer(err),
    }
}

fn get_share_id_download(app: &App, req: &Incoming<'_>, id: &str) -> Answer {
    if !is_hex16(id) {
        return no_route(req);
    }
    if !may_open(app, req, id) {
        return refuse(404, "This template was deleted.");
    }
    match template_files(app, id) {
        Ok((slug, files)) => {
            let bytes = zip_folder(&slug, &files);
            Answer::Bytes {
                status: 200,
                headers: vec![
                    ("content-type".to_owned(), "application/zip".to_owned()),
                    ("content-length".to_owned(), bytes.len().to_string()),
                    (
                        "content-disposition".to_owned(),
                        format!("attachment; filename=\"{slug}.zip\""),
                    ),
                    ("cache-control".to_owned(), "no-store".to_owned()),
                ],
                body: bytes,
            }
        }
        Err(err) => share_error_answer(err),
    }
}

// ---- Teams Export / Import handlers ---------------------------------------------------------

fn post_teams_export(app: &App, req: &Incoming<'_>) -> Answer {
    let body = match read_body_limited(req.body_slice(), TEAMS_EXPORT_BODY_LIMIT_BYTES) {
        Ok(v) => v,
        Err(ans) => return ans,
    };
    if body.get("format").and_then(Value::as_str) != Some("backup") {
        return refuse(
            400,
            "Only backups are exported here. Share a bot or a department as a template instead.",
        );
    }
    let profile_name = app
        .person_name()
        .map(|s| trim(&s).to_owned())
        .filter(|s| !s.is_empty());
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| match profile_name {
            Some(p) => format!("{p}'s Team"),
            None => "My OpenMaus Team".to_owned(),
        });

    let mut store = app.store();
    let visible = VisibleSet::new(&store.bots, req.viewer.clone());
    let has_exportable = store.bots.iter().any(|b| visible.bot(b));
    if !has_exportable {
        return refuse(400, "Create a bot before exporting your team");
    }
    match create_team_backup(app, &mut store, &name, &visible) {
        Ok(doc) => json_answer(200, doc),
        Err(err) => refuse(400, &err),
    }
}

fn visibility_to_value(vis: &BotVisibility) -> Value {
    match vis {
        BotVisibility::Everyone => json!("everyone"),
        BotVisibility::Admins => json!("admins"),
        BotVisibility::People(people) => json!({ "people": people }),
    }
}

fn post_teams_import(app: &App, req: &Incoming<'_>) -> Answer {
    let mode = param(req.query, "mode").unwrap_or_else(|| "add".to_owned());
    if mode == "replace" {
        return refuse(
            400,
            "Replacing your team is no longer supported. Reopen Import in the updated app to add bots alongside your existing conversations.",
        );
    }
    if mode != "add" && mode != "project" {
        return refuse(400, "Team import mode must be add or project");
    }
    if mode == "project"
        && let Some(requested) = param(req.query, "cwd")
        && let Err(err) = validate_bot_cwd(&Value::String(requested))
    {
        return refuse(400, &err);
    }
    let import_visibility: Option<Value> = if let Some(raw_vis) = param(req.query, "visibility") {
        let parsed_val = if trim(&raw_vis).starts_with('{') {
            serde_json::from_str::<Value>(&raw_vis).unwrap_or(Value::String(raw_vis))
        } else {
            Value::String(raw_vis)
        };
        match parse_visibility(&parsed_val) {
            Ok(v) => Some(visibility_to_value(&v)),
            Err(err) => return refuse(400, &err),
        }
    } else {
        None
    };

    let body = match read_body_limited(req.body_slice(), TEAMS_IMPORT_BODY_LIMIT_BYTES) {
        Ok(v) => v,
        Err(ans) => return ans,
    };

    if body.get("format").and_then(Value::as_str) == Some("openmaus.backup") {
        if mode != "add" {
            return refuse(
                400,
                "Import backups alongside your existing bots; project mode is only for templates",
            );
        }
        let mut store = app.store();
        return match import_team_backup(app, &mut store, &body, import_visibility.as_ref()) {
            ImportBackupOutcome::Ok(reply) => json_answer(201, reply),
            ImportBackupOutcome::Bad(err) => refuse(400, &err),
            ImportBackupOutcome::NotPorted(reason) => Answer::NotPorted(reason),
        };
    }

    let opts = ImportOptions {
        mode: &mode,
        visibility: import_visibility.as_ref(),
        no_department: false,
    };

    let outcome = if is_bot_package(&body) {
        let doc = match parse_package_document(&body, true) {
            Ok(d) => d,
            Err(err) => return refuse(400, &err.message),
        };
        let mut store = app.store();
        import_package_document(app, &mut store, &doc, &opts)
    } else {
        let manifest = match parse_team_manifest(&body) {
            Ok(m) => m,
            Err(err) => return refuse(400, &err),
        };
        let mut store = app.store();
        import_team_manifest(&mut store, &manifest, &opts)
    };

    match outcome {
        ImportOutcome::Ok(s) => json_answer(
            201,
            json!({
                "name": s.name,
                "section": s.section,
                "bots": s.bots,
                "groups": [],
                "routines": [],
                "offeredSkills": s.offered_skills,
                "connections": [],
                "skipped": [],
                "brief": s.brief,
                "notes": s.notes,
                "presets": [],
            }),
        ),
        ImportOutcome::Error {
            status,
            code: Some(code),
            message,
        } => json_answer(status, json!({ "error": message, "code": code })),
        ImportOutcome::Error {
            status,
            code: None,
            message,
        } => refuse(status, &message),
        ImportOutcome::NotPorted(reason) => Answer::NotPorted(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    use crate::config::Settings;
    use crate::visibility::Viewer;

    fn test_app() -> (Arc<App>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("orb-f49-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"profile":{"name":"Ada"},"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
        )
        .unwrap();
        let env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
        let app = App::open(Settings::load(&dir, &env).unwrap()).unwrap();
        (app, dir)
    }

    async fn req_json(
        app: &Arc<App>,
        method: &str,
        path_and_query: &str,
        body: &[u8],
    ) -> (u16, Value) {
        let (path, query) = path_and_query
            .split_once('?')
            .unwrap_or((path_and_query, ""));
        let ans = app
            .handle(Incoming {
                method,
                path,
                query,
                last_event_id: None,
                viewer: Viewer::All,
                is_admin: true,
                is_paired_session: false,
                companion: false,
                actor_key: None,
                sender: None,
                session_id: None,
                session_live: None,
                authorization: None,
                content_type: Some("application/json".to_owned()),
                content_length: None,
                range: None,
                computer_secret: None,
                if_none_match: None,
                companion_device: None,
                has_origin: false,
                is_same_origin: true,
                is_service: false,
                companion_device_header: None,
                body,
                body_too_large: false,
            })
            .await;
        match ans {
            Answer::Json(s, text) => (s, serde_json::from_str(&text).unwrap()),
            Answer::NotPorted(msg) => (501, json!({ "error": msg })),
            Answer::Bytes { status, body, .. } => (status, json!({ "bytesLen": body.len() })),
            Answer::Empty(s, _) => (s, Value::Null),
            Answer::Pass => (599, json!({ "pass": true })),
            Answer::Events(_) => (200, json!({ "sse": true })),
        }
    }

    #[test]
    fn yaml_roundtrip_and_alias_rejection() {
        let doc = json!({
            "botmrr": 2,
            "id": "my-bot",
            "name": "Scout: Lead",
            "notes": "Line 1\nLine 2\n",
            "flags": [true, false, null, 42, 3.5],
            "empty": [],
            "obj": {},
            "agents": [{ "key": "scout", "name": "Scout", "skills": ["daily-check"] }],
        });
        let text = yaml::stringify_yaml(&doc);
        let parsed = yaml::parse_yaml(&text).unwrap();
        assert_eq!(parsed, doc);
        assert!(yaml::parse_yaml("a: &x 1\nb: *x\n").is_err());
    }

    #[test]
    fn zip_crc32_and_store_header() {
        assert_eq!(zip::crc32(b"123456789"), 0xcbf4_3926);
        let archive = zip::zip_folder("scout", &[("bot.md".to_owned(), b"hello".to_vec())]);
        assert_eq!(&archive[0..4], &0x0403_4b50u32.to_le_bytes());
        assert!(archive.windows(12).any(|w| w == b"scout/bot.md"));
        assert!(archive.windows(5).any(|w| w == b"hello"));
    }

    #[tokio::test]
    async fn f49_org_team_library_and_share_lifecycle() {
        let (app, dir) = test_app();

        // Org library defaults & validations
        let (s, v) = req_json(&app, "GET", "/api/org-library", b"").await;
        assert_eq!(s, 200);
        assert_eq!(v, json!({ "organization": null, "packages": [] }));

        let (s, v) = req_json(
            &app,
            "GET",
            "/api/org-library/packages/00000000-0000-4000-8000-000000000099",
            b"",
        )
        .await;
        assert_eq!(s, 404);
        assert_eq!(v["code"], "not_listed");

        let (s, _) = req_json(&app, "GET", "/api/org-library/packages/not-a-uuid", b"").await;
        assert_eq!(s, 404);

        let (s, _) = req_json(&app, "POST", "/api/org-library/add", b"{}").await;
        assert_eq!(s, 400);

        let (s, v) = req_json(
            &app,
            "POST",
            "/api/org-library/add",
            br#"{"packageId":"00000000-0000-4000-8000-000000000099"}"#,
        )
        .await;
        assert_eq!(s, 404);
        assert_eq!(v["code"], "not_listed");

        let (s, v) = req_json(&app, "GET", "/api/org-library/skills", b"").await;
        assert_eq!(s, 200);
        assert_eq!(v, json!({ "organization": null, "skills": [] }));

        let (s, _) = req_json(&app, "POST", "/api/org-library/skills", b"{}").await;
        assert_eq!(s, 400);

        let (s, v) = req_json(
            &app,
            "POST",
            "/api/org-library/skills",
            br#"{"botId":"b1","installId":"0123456789abcdef0123456789abcdef","name":"s1"}"#,
        )
        .await;
        assert_eq!(s, 404);
        assert_eq!(v["code"], "not_listed");

        // Team library 501 boundaries + validation
        let (s, _) = req_json(&app, "GET", "/api/team-library/catalog", b"").await;
        assert_eq!(s, 501);
        let (s, _) = req_json(&app, "GET", "/api/team-library/teams/nonexistent-team", b"").await;
        assert_eq!(s, 501);
        let (s, _) = req_json(&app, "POST", "/api/team-library/github", b"{}").await;
        assert_eq!(s, 400);
        let (s, v) = req_json(
            &app,
            "POST",
            "/api/team-library/github",
            br#"{"url":"http://github.com/acme/repo"}"#,
        )
        .await;
        assert_eq!(s, 400);
        assert_eq!(v["error"], "Only public HTTPS GitHub links are supported");
        let (s, _) = req_json(
            &app,
            "POST",
            "/api/team-library/github",
            br#"{"url":"https://github.com/acme/repo"}"#,
        )
        .await;
        assert_eq!(s, 501);

        // Share github & library
        let (s, v) = req_json(&app, "GET", "/api/share/github", b"").await;
        assert_eq!(s, 200);
        assert_eq!(v["connected"], false);

        let (s, _) = req_json(&app, "GET", "/api/share/library", b"").await;
        assert_eq!(s, 404);
        let (s, _) = req_json(&app, "DELETE", "/api/share/library/nonexistent-slug", b"").await;
        assert_eq!(s, 404);

        // Create a bot and run full share export -> get -> publish -> publish-repo -> save -> download -> preview -> import -> delete
        let (s, created) = req_json(
            &app,
            "POST",
            "/api/bots",
            br#"{"name":"Scout","title":"Researcher","description":"Finds facts"}"#,
        )
        .await;
        assert_eq!(s, 201);
        let bot_id = created["bot"]["id"].as_str().unwrap().to_owned();

        let (s, card) = req_json(
            &app,
            "POST",
            "/api/share/export",
            format!(r#"{{"botId":"{bot_id}"}}"#).as_bytes(),
        )
        .await;
        assert_eq!(s, 201);
        let tpl_id = card["id"].as_str().unwrap().to_owned();
        assert_eq!(tpl_id.len(), 16);
        assert_eq!(card["scope"], "bot");
        assert_eq!(card["status"], "draft");
        assert_eq!(card["fallback"], "unavailable");

        let (s, got) = req_json(&app, "GET", &format!("/api/share/{tpl_id}"), b"").await;
        assert_eq!(s, 200);
        assert_eq!(got["card"]["id"], tpl_id);
        assert_eq!(got["details"]["bots"][0]["name"], "Scout");

        let (s, pub_card) =
            req_json(&app, "POST", &format!("/api/share/{tpl_id}/publish"), b"{}").await;
        assert_eq!(s, 200);
        assert_eq!(pub_card["status"], "draft");
        assert_eq!(pub_card["fallback"], "unavailable");

        let (s, pr_bad) = req_json(
            &app,
            "POST",
            &format!("/api/share/{tpl_id}/publish-repo"),
            br#"{"repo":"nope"}"#,
        )
        .await;
        assert_eq!(s, 400);
        assert_eq!(pr_bad["error"], "Write the repository as owner/repo.");

        let (s, pr_nc) = req_json(
            &app,
            "POST",
            &format!("/api/share/{tpl_id}/publish-repo"),
            br#"{"repo":"acme/playbooks"}"#,
        )
        .await;
        assert_eq!(s, 409);
        assert_eq!(pr_nc["code"], "github_not_connected");

        let save_dir = dir.join("saved-out");
        std::fs::create_dir_all(&save_dir).unwrap();
        let (s, saved) = req_json(
            &app,
            "POST",
            &format!("/api/share/{tpl_id}/save"),
            serde_json::to_vec(&json!({ "path": save_dir.to_string_lossy() }))
                .unwrap()
                .as_slice(),
        )
        .await;
        assert_eq!(s, 200);
        let saved_path = saved["path"].as_str().unwrap().to_owned();
        assert!(Path::new(&saved_path).join("bot.md").exists());

        // Download zip
        let (s, dl) = req_json(&app, "GET", &format!("/api/share/{tpl_id}/download"), b"").await;
        assert_eq!(s, 200);
        assert!(dl["bytesLen"].as_u64().unwrap() > 50);

        // Preview & import from saved disk folder
        let (s, prev) = req_json(
            &app,
            "POST",
            "/api/share/import?preview=1",
            serde_json::to_vec(&json!({ "path": saved_path }))
                .unwrap()
                .as_slice(),
        )
        .await;
        assert_eq!(s, 200);
        assert_eq!(prev["details"]["bots"][0]["name"], "Scout");

        let (s, imp) = req_json(
            &app,
            "POST",
            "/api/share/import",
            serde_json::to_vec(&json!({ "path": saved_path }))
                .unwrap()
                .as_slice(),
        )
        .await;
        assert_eq!(s, 201);
        assert_eq!(imp["bots"][0]["name"], "Scout 2");

        // Delete template
        let (s, del) = req_json(&app, "DELETE", &format!("/api/share/{tpl_id}"), b"").await;
        assert_eq!(s, 200);
        assert_eq!(del["ok"], true);
        let (s, _) = req_json(&app, "GET", &format!("/api/share/{tpl_id}"), b"").await;
        assert_eq!(s, 404);

        // Teams export backup -> import backup roundtrip
        let (s, bad_exp) = req_json(&app, "POST", "/api/teams/export", b"{}").await;
        assert_eq!(s, 400);
        assert_eq!(
            bad_exp["error"],
            "Only backups are exported here. Share a bot or a department as a template instead."
        );

        let (s, backup) = req_json(
            &app,
            "POST",
            "/api/teams/export",
            br#"{"format":"backup","name":"My Backup"}"#,
        )
        .await;
        assert_eq!(s, 200);
        assert_eq!(backup["format"], "openmaus.backup");
        assert_eq!(backup["version"], 1);
        assert_eq!(backup["name"], "My Backup");
        assert!(backup["bots"].as_array().unwrap().len() >= 2);

        let (s, imported_bk) = req_json(
            &app,
            "POST",
            "/api/teams/import",
            serde_json::to_vec(&backup).unwrap().as_slice(),
        )
        .await;
        assert_eq!(s, 201);
        assert_eq!(imported_bk["name"], "My Backup");
        assert!(imported_bk["bots"].as_array().unwrap().len() >= 2);

        // Teams import legacy openmaus.team v2 manifest
        let manifest = json!({
            "format": "openmaus.team",
            "version": 2,
            "team": {
                "name": "Ops Crew",
                "members": [{
                    "key": "ops",
                    "name": "Ops Bot",
                    "appearance": { "color": "teal" }
                }]
            }
        });
        let (s, imp_m) = req_json(
            &app,
            "POST",
            "/api/teams/import",
            serde_json::to_vec(&manifest).unwrap().as_slice(),
        )
        .await;
        assert_eq!(s, 201);
        assert_eq!(imp_m["name"], "Ops Crew");
        assert_eq!(imp_m["bots"][0]["name"], "Ops Bot");

        app.sessions.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn f49_secret_redaction_on_export_and_secret_refusal_on_publish() {
        let (app, dir) = test_app();
        let (s, created) = req_json(
            &app,
            "POST",
            "/api/bots",
            br#"{"name":"Leaky","title":"Helper"}"#,
        )
        .await;
        assert_eq!(s, 201);
        let bot_id = created["bot"]["id"].as_str().unwrap().to_owned();
        let (s, _) = req_json(
            &app,
            "PATCH",
            &format!("/api/bots/{bot_id}"),
            br#"{"soul":"Token sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaa here"}"#,
        )
        .await;
        assert_eq!(s, 200);

        let (s, card) = req_json(
            &app,
            "POST",
            "/api/share/export",
            format!(r#"{{"botId":"{bot_id}"}}"#).as_bytes(),
        )
        .await;
        assert_eq!(s, 201);
        assert!(card["redacted"].as_u64().unwrap() >= 1);
        let tpl_id = card["id"].as_str().unwrap().to_owned();

        // Exported bot.md (under the bot's own templates folder) must not hold the raw secret.
        let bot_md = crate::workspace::workspace_dir(&dir, &bot_id)
            .join("templates")
            .join("leaky")
            .join("bot.md");
        let text = std::fs::read_to_string(&bot_md).unwrap();
        assert!(!text.contains("sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaa"));

        // Manually re-introducing a secret into the draft folder makes publish fail safely.
        let tainted = text.replace(
            "redacted-secret",
            "sk-ant-api03-bbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        );
        let tainted = if tainted == text {
            text.replace("Leaky", "Leaky sk-ant-api03-bbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        } else {
            tainted
        };
        std::fs::write(&bot_md, tainted).unwrap();
        let (s, pub_card) =
            req_json(&app, "POST", &format!("/api/share/{tpl_id}/publish"), b"{}").await;
        assert_eq!(s, 200);
        assert_eq!(pub_card["status"], "failed");
        assert!(
            pub_card["error"]
                .as_str()
                .unwrap()
                .contains("looks like a key or password")
        );

        app.sessions.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn f49_not_ported_boundaries_do_not_mutate_state() {
        let (app, dir) = test_app();
        let initial_bots = app.store().bots.len();

        // Remote team library catalog / team fetch (slug validated first)
        let (s, v) = req_json(&app, "GET", "/api/team-library/catalog", b"").await;
        assert_eq!(s, 501);
        assert!(v["error"].as_str().unwrap().contains("F49"));

        let (s, _) = req_json(&app, "GET", "/api/team-library/teams/engineering", b"").await;
        assert_eq!(s, 501);
        let (s, v) = req_json(&app, "GET", "/api/team-library/teams/-bad-slug", b"").await;
        assert_eq!(s, 404);
        assert!(v["error"].as_str().unwrap().starts_with("no route:"));

        // Remote GitHub URL fetch on team-library/github and share/import
        let (s, _) = req_json(
            &app,
            "POST",
            "/api/team-library/github",
            br#"{"url":"https://github.com/acme/teams"}"#,
        )
        .await;
        assert_eq!(s, 501);
        let (s, _) = req_json(
            &app,
            "POST",
            "/api/share/import",
            br#"{"url":"https://github.com/acme/teams"}"#,
        )
        .await;
        assert_eq!(s, 501);

        // Backup containing rooms or routines -> 501 before creating any bots
        let backup_with_group = json!({
            "format": "openmaus.backup",
            "version": 1,
            "name": "RoomBackup",
            "exportedAt": 1_790_000_000_000i64,
            "warnings": [],
            "bots": [{
                "key": "a", "name": "A", "title": "", "description": "",
                "color": "blue", "chiefOfStaff": false, "hidden": false, "playbooks": [],
                "activeTask": "t1",
                "tasks": [{ "key": "t1", "title": "Main", "createdAt": 1_790_000_000_000i64, "activeLeafId": null, "messages": [] }]
            }],
            "groups": [{
                "key": "g1", "name": "Room", "memberIds": ["a"], "dm": false, "bulletin": "",
                "defaultResponder": { "kind": "mentions" },
                "activeTask": "gt1",
                "tasks": [{ "key": "gt1", "title": "Main", "createdAt": 1_790_000_000_000i64, "activeLeafId": null, "messages": [] }]
            }],
            "routines": []
        });
        let (s, _) = req_json(
            &app,
            "POST",
            "/api/teams/import",
            serde_json::to_vec(&backup_with_group).unwrap().as_slice(),
        )
        .await;
        assert_eq!(s, 501);

        // Package containing rooms -> 501 before creating any bots
        let pkg_with_room = json!({
            "format": "openmaus.package",
            "version": 2,
            "package": {
                "id": "with-room", "release": "1.0.0", "name": "With Room",
                "tagline": "Test", "summary": "Test room boundary", "category": "Operations",
                "author": { "name": "Ada" }, "license": "Unspecified",
                "outcomes": ["Test"], "setupMinutes": 2,
                "requirements": { "apps": [], "capabilities": [] },
                "team": { "name": "With Room" },
                "agents": [{ "key": "a", "name": "A", "appearance": { "color": "blue" } }],
                "rooms": [{ "key": "r1", "name": "Standup", "members": ["a"], "defaultResponder": { "kind": "mentions" } }]
            }
        });
        let (s, _) = req_json(
            &app,
            "POST",
            "/api/teams/import",
            serde_json::to_vec(&pkg_with_room).unwrap().as_slice(),
        )
        .await;
        assert_eq!(s, 501);

        // Project-mode team manifest -> 501 before creating any bots
        let manifest_v2 = json!({
            "format": "openmaus.team",
            "version": 2,
            "team": {
                "name": "ProjTeam",
                "members": [{ "key": "p", "name": "ProjBot", "appearance": { "color": "green" } }]
            }
        });
        let (s, _) = req_json(
            &app,
            "POST",
            "/api/teams/import?mode=project",
            serde_json::to_vec(&manifest_v2).unwrap().as_slice(),
        )
        .await;
        assert_eq!(s, 501);

        assert_eq!(app.store().bots.len(), initial_bots);

        app.sessions.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn f49_department_export_with_brief_skills_and_backup_memory_roundtrip() {
        let (app, dir) = test_app();

        // Create two bots in department "Research", set brief, add a bot skill with side file, add memory + message.
        let (s, b1) = req_json(
            &app,
            "POST",
            "/api/bots",
            br#"{"name":"Lead","section":"Research","title":"Lead","soul":"Guide the team."}"#,
        )
        .await;
        assert_eq!(s, 201);
        let lead_id = b1["bot"]["id"].as_str().unwrap().to_owned();
        let lead_thread = b1["bot"]["threadId"].as_str().unwrap().to_owned();

        let (s, _) = req_json(
            &app,
            "POST",
            "/api/bots",
            br#"{"name":"Analyst","section":"Research","title":"Analyst","soul":"Check facts."}"#,
        )
        .await;
        assert_eq!(s, 201);

        crate::section_context::write_section_context(
            &dir,
            Some("Research"),
            "Focus on primary sources.",
            1_790_000_000_000,
        )
        .unwrap();

        let skill_md =
            "---\nname: digest\ndescription: Builds a digest\n---\nSummarize findings.\n";
        let side_files = vec![(
            "notes/guide.md".to_owned(),
            "# Guide\nStay crisp.\n".to_owned(),
        )];
        crate::skills::install_skill_with_files(&dir, &lead_id, "local", skill_md, &side_files)
            .unwrap();

        // Write MEMORY.md and a topic note on Lead for backup roundtrip.
        let ws = crate::workspace::ensure_workspace(&dir, &lead_id, None).unwrap();
        std::fs::write(ws.join("MEMORY.md"), "# Memory\nAlways cite sources.\n").unwrap();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        std::fs::write(ws.join("memory").join("style.md"), "Short bullets.\n").unwrap();
        let msg_at = crate::js::now_ms() + 10_000;
        {
            let mut store = app.store();
            let mut msg = crate::js::Obj::new();
            msg.insert("kind".into(), json!("text"));
            msg.insert("role".into(), json!("user"));
            msg.insert("text".into(), json!("Prepare the weekly digest."));
            msg.insert("at".into(), json!(msg_at));
            store.append_message(&lead_thread, msg).unwrap();
        }

        // Department share export -> save -> re-import from disk folder.
        let (s, dept_card) = req_json(
            &app,
            "POST",
            "/api/share/export",
            br#"{"department":"Research"}"#,
        )
        .await;
        assert_eq!(s, 201);
        assert_eq!(dept_card["scope"], "department");
        assert_eq!(dept_card["counts"]["bots"], 2);
        assert_eq!(dept_card["counts"]["skills"], 1);
        let tpl_id = dept_card["id"].as_str().unwrap().to_owned();

        let save_dir = dir.join("dept-saved");
        std::fs::create_dir_all(&save_dir).unwrap();
        let (s, saved) = req_json(
            &app,
            "POST",
            &format!("/api/share/{tpl_id}/save"),
            serde_json::to_vec(&json!({ "path": save_dir.to_string_lossy() }))
                .unwrap()
                .as_slice(),
        )
        .await;
        assert_eq!(s, 200);
        let saved_path = saved["path"].as_str().unwrap().to_owned();
        assert!(Path::new(&saved_path).join("team.md").exists());
        assert!(
            Path::new(&saved_path)
                .join("skills/digest/notes/guide.md")
                .exists()
        );

        let (s, imp) = req_json(
            &app,
            "POST",
            "/api/share/import",
            serde_json::to_vec(&json!({ "path": saved_path }))
                .unwrap()
                .as_slice(),
        )
        .await;
        assert_eq!(s, 201);
        assert_eq!(imp["section"], "Research 2");
        assert_eq!(imp["brief"], true);
        assert_eq!(imp["bots"].as_array().unwrap().len(), 2);

        // Full backup export -> import with visibility=admins -> verify memory + transcript + lastThreadOrderAt.
        let (s, bk) = req_json(
            &app,
            "POST",
            "/api/teams/export",
            br#"{"format":"backup","name":"Roundtrip Backup"}"#,
        )
        .await;
        assert_eq!(s, 200);
        let (s, restored) = req_json(
            &app,
            "POST",
            "/api/teams/import?visibility=admins",
            serde_json::to_vec(&bk).unwrap().as_slice(),
        )
        .await;
        assert_eq!(s, 201);
        let restored_bots = restored["bots"].as_array().unwrap();
        let restored_lead = restored_bots
            .iter()
            .find(|b| {
                b["messages"]
                    .as_array()
                    .is_some_and(|ms| ms.iter().any(|m| m["text"] == "Prepare the weekly digest."))
            })
            .expect("restored Lead bot with digest message");
        assert_eq!(restored_lead["visibility"], "admins");
        assert_eq!(restored_lead["tasks"][0]["lastThreadOrderAt"], msg_at);
        let restored_ws =
            crate::workspace::workspace_dir(&dir, restored_lead["id"].as_str().unwrap());
        assert!(
            std::fs::read_to_string(restored_ws.join("MEMORY.md"))
                .unwrap()
                .contains("Always cite sources.")
        );
        assert!(
            std::fs::read_to_string(restored_ws.join("memory").join("style.md"))
                .unwrap()
                .contains("Short bullets.")
        );

        app.sessions.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn f49_share_visibility_and_invalid_id_no_route() {
        let (app, dir) = test_app();

        // Create an admin-only bot and export it.
        let (s, created) = req_json(
            &app,
            "POST",
            "/api/bots",
            br#"{"name":"SecretAgent","visibility":"admins"}"#,
        )
        .await;
        assert_eq!(s, 201);
        let bot_id = created["bot"]["id"].as_str().unwrap().to_owned();
        let (s, card) = req_json(
            &app,
            "POST",
            "/api/share/export",
            format!(r#"{{"botId":"{bot_id}"}}"#).as_bytes(),
        )
        .await;
        assert_eq!(s, 201);
        let tpl_id = card["id"].as_str().unwrap().to_owned();

        // Non-hex16 IDs return 404 no route.
        let (s, v) = req_json(
            &app,
            "GET",
            "/api/share/00000000-0000-4000-8000-000000000099",
            b"",
        )
        .await;
        assert_eq!(s, 404);
        assert!(v["error"].as_str().unwrap().starts_with("no route:"));
        let (s, v) = req_json(&app, "GET", "/api/share/zzzzzzzzzzzzzzzz", b"").await;
        assert_eq!(s, 404);
        assert!(v["error"].as_str().unwrap().starts_with("no route:"));

        // A member viewer who cannot see the admin-only bot cannot view its share template.
        let member_ans = app
            .handle(Incoming {
                method: "GET",
                path: &format!("/api/share/{tpl_id}"),
                query: "",
                last_event_id: None,
                viewer: Viewer::Member {
                    email: Some("bob@example.test".to_owned()),
                },
                is_admin: false,
                is_paired_session: true,
                companion: false,
                actor_key: None,
                sender: None,
                session_id: None,
                session_live: None,
                authorization: None,
                content_type: None,
                content_length: None,
                range: None,
                computer_secret: None,
                if_none_match: None,
                companion_device: None,
                has_origin: false,
                is_same_origin: true,
                is_service: false,
                companion_device_header: None,
                body: b"",
                body_too_large: false,
            })
            .await;
        match member_ans {
            Answer::Json(status, body) => {
                assert_eq!(status, 404);
                assert!(body.contains("This template was deleted."));
            }
            _ => panic!("expected 404 json for hidden bot template"),
        }

        app.sessions.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
