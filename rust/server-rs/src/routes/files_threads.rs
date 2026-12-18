//! F29 (`K211`) routes: attachments, file uploads, attachment storage, team files (404 on personal
//! server), and thread export / message image / tool output / hardened message file delivery
//! (`server/routes/threads.ts`, `server/routes/team-files.ts`).

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::attachments::{
    AudioRange, FILE_MAX_BYTES, IMAGE_MAX_BYTES, XMIND_MIME, extension_for_file_mime,
    extension_for_mime, is_uploaded_name, kept_attachment_names, normalized_mime,
    parse_audio_range, sanitize_shared_file_name, validate_attachment_upload_id,
};
use crate::js::{Obj, get, get_str, stringify_pretty, stringify_raw};
use crate::message_file::{
    MESSAGE_FILE_DOWNLOAD_MAX_BYTES, MESSAGE_FILE_MAX_BYTES, MessageFileError, MessageMediaGrant,
    capped_media_range, decode_base64_lenient, delivered_copy, folder_listing_json,
    is_streamable_media_mime, list_message_folder, message_attachment_name,
    message_file_disposition, message_file_download_name, message_file_roots,
    message_folder_entry_name, message_image_target_at, message_references_file, open_message_file,
    open_message_folder_entry, referenced_file_name,
};
use crate::routes::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use crate::routes::{Answer, Incoming, failed, json_answer, param, read_body, refuse};
use crate::turn::App;

pub(super) const ROUTES: &[RouteSpec] = &[
    // Attachment storage (admin-only via auth gate; paired admin allowed)
    RouteSpec {
        label: "GET /api/attachment-storage",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("attachment-storage")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(get_attachment_storage),
    },
    RouteSpec {
        label: "POST /api/attachment-storage",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("attachment-storage")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(post_attachment_storage),
    },
    // Attachment and file uploads / downloads / deletes
    RouteSpec {
        label: "POST /api/attachments",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("attachments")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(post_attachments),
    },
    RouteSpec {
        label: "GET /api/attachments/{name}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("attachments"), Seg::FileName]),
        paired_allowed: true,
        handler: RouteHandler::Sync(get_attachment),
    },
    RouteSpec {
        label: "DELETE /api/attachments/{name}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("attachments"), Seg::FileName]),
        paired_allowed: true,
        handler: RouteHandler::Sync(delete_attachment),
    },
    // Non-matching `/api/attachments/...` paths (percent-encoded traversal, trailing slash,
    // unsupported methods) have no other route on the original server and answer `404 no route`
    // directly instead of falling back or returning `501` for paired admin sessions.
    RouteSpec {
        label: "ANY /api/attachments/*",
        method: None,
        pattern: RoutePattern::Prefix("/api/attachments/"),
        paired_allowed: true,
        handler: RouteHandler::Sync(no_route),
    },
    RouteSpec {
        label: "POST /api/files",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("files")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(post_files),
    },
    // Team files (inactive on personal self-hosted servers: `PASS` -> `404 no route`)
    RouteSpec {
        label: "GET /api/team-files",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-files")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(team_files_inactive),
    },
    RouteSpec {
        label: "GET /api/team-files/file",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-files"), Seg::Lit("file")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(team_files_inactive),
    },
    RouteSpec {
        label: "PUT /api/team-files/file",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-files"), Seg::Lit("file")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(team_files_inactive),
    },
    RouteSpec {
        label: "POST /api/team-files/folder",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-files"), Seg::Lit("folder")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(team_files_inactive),
    },
    RouteSpec {
        label: "POST /api/team-files/rename",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-files"), Seg::Lit("rename")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(team_files_inactive),
    },
    RouteSpec {
        label: "POST /api/team-files/delete",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("team-files"), Seg::Lit("delete")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(team_files_inactive),
    },
    // Thread export, message image, tool output, and hardened message file delivery
    RouteSpec {
        label: "GET /api/threads/{id}/export",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("threads"), Seg::Id, Seg::Lit("export")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(get_thread_export),
    },
    RouteSpec {
        label: "GET /api/threads/{id}/messages/{id}/image",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("threads"),
            Seg::Id,
            Seg::Lit("messages"),
            Seg::Id,
            Seg::Lit("image"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(get_message_image),
    },
    RouteSpec {
        label: "GET /api/threads/{id}/messages/{id}/tool",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("threads"),
            Seg::Id,
            Seg::Lit("messages"),
            Seg::Id,
            Seg::Lit("tool"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(get_message_tool),
    },
    RouteSpec {
        label: "GET /api/threads/{id}/messages/{id}/file",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("threads"),
            Seg::Id,
            Seg::Lit("messages"),
            Seg::Id,
            Seg::Lit("file"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(handle_message_file),
    },
    RouteSpec {
        label: "POST /api/threads/{id}/messages/{id}/file",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("threads"),
            Seg::Id,
            Seg::Lit("messages"),
            Seg::Id,
            Seg::Lit("file"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(handle_message_file),
    },
];

fn uploader_of(request: &Incoming<'_>) -> String {
    if request.is_paired_session
        && let Some(actor) = request.actor_key.as_deref()
    {
        return actor.to_owned();
    }
    if let Some(device) = request.companion_device.as_deref() {
        return format!("companion:{device}");
    }
    "local".to_owned()
}

fn media_viewer_key(request: &Incoming<'_>) -> String {
    if request.is_paired_session
        && let Some(sid) = request.session_id.as_deref()
    {
        return format!("session:{sid}");
    }
    "loopback".to_owned()
}

fn parse_declared_length(raw: Option<&str>) -> Result<Option<u64>, Answer> {
    let Some(text) = raw else {
        return Ok(None);
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(refuse(400, "content-length must be a non-negative integer"));
    }
    // Match `Number.isSafeInteger(Number(rawLength)) && declaredLength >= 0`.
    let parsed: u64 = trimmed
        .parse()
        .ok()
        .filter(|&n| n <= 9_007_199_254_740_991)
        .ok_or_else(|| refuse(400, "content-length must be a non-negative integer"))?;
    Ok(Some(parsed))
}

fn collect_attachment_paths_from_owners(owners: &[Value]) -> Option<Vec<String>> {
    let mut paths = Vec::new();
    for owner in owners {
        let Some(att_val) = owner.get("attachments") else {
            continue;
        };
        let arr = att_val.as_array()?;
        for item in arr {
            let path = item.get("path")?.as_str()?;
            paths.push(path.to_owned());
        }
    }
    Some(paths)
}

/// Computes `keptAttachments()` from the live store and data-dir files (`server/index.ts:11976`).
/// Returns `None` if `routines.json` exists on disk but is unreadable or has malformed attachments.
fn compute_kept_attachments(app: &App) -> Option<HashSet<String>> {
    let data_dir = app.data_dir();
    let mut urls: Vec<String> = Vec::new();
    {
        let store = app.store();
        for bot in &store.bots {
            if let Some(url) = get_str(bot, "avatarUrl") {
                urls.push(url.to_owned());
            }
        }
    }
    // Live profile avatarUrl from config.json (falling back to settings).
    let cfg_path = data_dir.join("config.json");
    if let Ok(raw) = fs::read_to_string(&cfg_path)
        && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
        && let Some(url) = parsed.pointer("/profile/avatarUrl").and_then(Value::as_str)
    {
        urls.push(url.to_owned());
    } else if let Some(url) = app.profile_avatar_url() {
        urls.push(url);
    }

    let mut paths: Vec<String> = Vec::new();
    // workspace-banner.json
    if let Ok(raw) = fs::read_to_string(data_dir.join("workspace-banner.json"))
        && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
        && let Some(name) = parsed.get("name").and_then(Value::as_str)
    {
        paths.push(name.to_owned());
    }
    // routines.json (if present, must parse cleanly like `routines.attachmentPaths()`)
    let routines_path = data_dir.join("routines.json");
    if routines_path.exists() {
        let raw = fs::read_to_string(&routines_path).ok()?;
        let parsed: Value = serde_json::from_str(&raw).ok()?;
        if let Some(routines) = parsed.get("routines").and_then(Value::as_array) {
            paths.extend(collect_attachment_paths_from_owners(routines)?);
        }
        if let Some(runs) = parsed.get("runs").and_then(Value::as_array) {
            paths.extend(collect_attachment_paths_from_owners(runs)?);
        }
    }
    // calendar-calls.json
    let calls_path = data_dir.join("calendar-calls.json");
    if let Ok(raw) = fs::read_to_string(&calls_path)
        && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
    {
        let list = parsed
            .as_array()
            .or_else(|| parsed.get("calls").and_then(Value::as_array));
        if let Some(calls) = list
            && let Some(call_paths) = collect_attachment_paths_from_owners(calls)
        {
            paths.extend(call_paths);
        }
    }

    // `turnAttachmentsByTurn` (`server/index.ts:11976`): on the original server, in-flight
    // `/api/internal/send-file`, `/api/internal/voice-note`, and image-generation tools park
    // attachments until their turn completes. None of those internal tools are ported in Rust yet
    // (they return `501`), so Rust currently holds zero in-flight parked turn attachments.

    Some(kept_attachment_names(
        urls.iter().map(|s| Some(s.as_str())),
        paths.iter().map(|s| Some(s.as_str())),
    ))
}

fn get_attachment_storage(app: &App, _request: Incoming<'_>, _params: &[&str]) -> Answer {
    let usage = app.attachments().storage_usage();
    json_answer(
        200,
        json!({
            "usedBytes": usage.used_bytes,
            "maxBytes": usage.max_bytes,
        }),
    )
}

fn post_attachment_storage(app: &App, _request: Incoming<'_>, _params: &[&str]) -> Answer {
    let Some(kept) = compute_kept_attachments(app) else {
        return refuse(503, "Routines are still loading. Try again in a moment.");
    };
    let cleared = app.attachments().clear_attachments(&kept, None);
    let usage = app.attachments().storage_usage();
    json_answer(
        200,
        json!({
            "removed": cleared.removed,
            "freedBytes": cleared.freed_bytes,
            "failed": cleared.failed,
            "usedBytes": usage.used_bytes,
            "maxBytes": usage.max_bytes,
        }),
    )
}

fn post_attachments(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let upload_id = match validate_attachment_upload_id(param(request.query, "uploadId").as_deref())
    {
        Ok(id) => id,
        Err(err) => return refuse(err.status, &err.message),
    };
    let mime = normalized_mime(request.content_type.as_deref());
    if mime
        .as_deref()
        .and_then(|m| extension_for_mime(Some(m)))
        .is_none()
    {
        return refuse(400, "content-type must be an image type");
    }
    let declared = match parse_declared_length(request.content_length.as_deref()) {
        Ok(v) => v,
        Err(ans) => return ans,
    };
    if declared.is_some_and(|len| len > IMAGE_MAX_BYTES as u64) {
        return refuse(413, &format!("image exceeds {IMAGE_MAX_BYTES} bytes"));
    }
    if request.body_too_large || request.body.len() > IMAGE_MAX_BYTES {
        return refuse(413, &format!("image exceeds {IMAGE_MAX_BYTES} bytes"));
    }
    let mime = mime.unwrap();
    match app
        .attachments()
        .save_image_upload(request.body, &mime, upload_id.as_deref())
    {
        Ok(saved) => {
            if let Some(name) = Path::new(&saved.path).file_name().and_then(|n| n.to_str()) {
                app.attachments().note_upload(&uploader_of(&request), name);
            }
            json_answer(
                201,
                json!({
                    "path": saved.path,
                    "mime": saved.mime,
                    "bytes": saved.bytes,
                }),
            )
        }
        Err(err) => refuse(err.status, &err.message),
    }
}

fn post_files(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let upload_id = match validate_attachment_upload_id(param(request.query, "uploadId").as_deref())
    {
        Ok(id) => id,
        Err(err) => return refuse(err.status, &err.message),
    };
    let Some(name) = param(request.query, "name").filter(|n| !n.is_empty()) else {
        return refuse(400, "name is required");
    };
    let declared = match parse_declared_length(request.content_length.as_deref()) {
        Ok(v) => v,
        Err(ans) => return ans,
    };
    if declared.is_some_and(|len| len > FILE_MAX_BYTES as u64) {
        return refuse(413, &format!("file exceeds {FILE_MAX_BYTES} bytes"));
    }
    if normalized_mime(request.content_type.as_deref()).as_deref() == Some(XMIND_MIME) {
        return Answer::NotPorted("POST /api/files for application/vnd.xmind.workbook".to_owned());
    }
    let raw_type = request.content_type.as_deref().unwrap_or("");
    if request.body_too_large {
        let normalized = if extension_for_file_mime(Some(raw_type)).is_some() {
            normalized_mime(Some(raw_type)).unwrap_or_else(|| "application/octet-stream".to_owned())
        } else {
            "application/octet-stream".to_owned()
        };
        if let Err(err) = sanitize_shared_file_name(&name, &normalized) {
            return refuse(err.status, &err.message);
        }
        return refuse(413, &format!("file exceeds {FILE_MAX_BYTES} bytes"));
    }
    match app.attachments().save_file_upload(
        request.body,
        &name,
        raw_type,
        upload_id.as_deref(),
        declared,
        true,
    ) {
        Ok(saved) => {
            if let Some(base) = Path::new(&saved.path).file_name().and_then(|n| n.to_str()) {
                app.attachments().note_upload(&uploader_of(&request), base);
            }
            json_answer(
                201,
                json!({
                    "path": saved.path,
                    "name": saved.name,
                    "mime": saved.mime,
                    "bytes": saved.bytes,
                }),
            )
        }
        Err(err) => refuse(err.status, &err.message),
    }
}

fn get_attachment(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let name = params[0];
    let Some((bytes, mime)) = app.attachments().read_attachment(name) else {
        return refuse(404, "no such attachment");
    };
    let size = bytes.len() as u64;
    let base_headers = |extra: Vec<(&str, String)>| {
        let mut headers = vec![
            ("content-type".to_owned(), mime.to_owned()),
            ("cache-control".to_owned(), "private, no-store".to_owned()),
            ("x-content-type-options".to_owned(), "nosniff".to_owned()),
        ];
        for (k, v) in extra {
            headers.push((k.to_owned(), v));
        }
        headers
    };
    if mime.starts_with("audio/") {
        match parse_audio_range(request.range.as_deref(), size) {
            AudioRange::Unsatisfiable => {
                return Answer::Bytes {
                    status: 416,
                    headers: base_headers(vec![("content-range", format!("bytes */{size}"))]),
                    body: Vec::new(),
                };
            }
            AudioRange::Range { start, end } => {
                let slice = bytes[start as usize..=end as usize].to_vec();
                return Answer::Bytes {
                    status: 206,
                    headers: base_headers(vec![
                        ("content-length", slice.len().to_string()),
                        ("content-range", format!("bytes {start}-{end}/{size}")),
                    ]),
                    body: slice,
                };
            }
            AudioRange::None => {}
        }
    }
    Answer::Bytes {
        status: 200,
        headers: base_headers(vec![("content-length", size.to_string())]),
        body: bytes,
    }
}

fn delete_attachment(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let name = params[0];
    let uploader = uploader_of(&request);
    if !is_uploaded_name(name) || !app.attachments().owns_upload(&uploader, name) {
        return refuse(404, "no such attachment");
    }
    let in_use = {
        let store = app.store();
        let avatar_url = format!("/api/attachments/{name}");
        let avatar_match = store
            .bots
            .iter()
            .any(|bot| get_str(bot, "avatarUrl") == Some(avatar_url.as_str()));
        if avatar_match {
            true
        } else {
            match store.threads_referencing(name) {
                Ok(threads) => !threads.is_empty(),
                Err(err) => return failed(err),
            }
        }
    };
    if in_use {
        return json_answer(
            409,
            json!({
                "error": "This file is already in a message, so it stays.",
                "errorKey": "serverError.attachment.alreadyInMessage",
            }),
        );
    }
    app.attachments().delete_attachment_by_name(name);
    json_answer(200, json!({ "ok": true }))
}

/// Direct `404 {"error":"no route: <METHOD> <PATH>"}` for matched but unhandled method/subpath
/// combinations (e.g. non-`[\w.-]+` `/api/attachments/...` or `HEAD .../file`).
fn no_route(_app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    refuse(
        404,
        &format!("no route: {} {}", request.method, request.path),
    )
}

/// On a personal self-hosted server (`CLOUD_TEAM == false`), `createTeamFilesRoutes` returns `PASS`
/// so the server answers `404 {"error":"no route: <METHOD> <PATH>"}`.
fn team_files_inactive(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    no_route(app, request, params)
}

fn export_filename(title: &str) -> String {
    let filtered: String = title
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' '))
        .collect();
    let trimmed = auth_rs::js::trim(&filtered);
    let chosen = if trimmed.is_empty() {
        "conversation"
    } else {
        trimmed
    };
    chosen.chars().take(60).collect()
}

fn speaker_of<'a>(user_name: &'a str, msg: &'a Obj) -> &'a str {
    msg.get("sender")
        .and_then(|s| s.get("name"))
        .and_then(Value::as_str)
        .unwrap_or(user_name)
}

fn get_thread_export(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let thread_id = params[0];
    let format = param(request.query, "format").unwrap_or_else(|| "markdown".to_owned());
    let (title, bot_name, messages) = {
        let mut store = app.store();
        let Some(bot) = store.bot_by_thread(thread_id) else {
            return refuse(404, "no such conversation");
        };
        if format != "markdown" && format != "json" {
            return refuse(400, "format must be markdown or json");
        }
        let bot_id = get_str(bot, "id").unwrap_or("").to_owned();
        let bot_name = get_str(bot, "name").unwrap_or("").to_owned();
        let task_title = store
            .task_by_thread(&bot_id, thread_id)
            .and_then(|t| get_str(t, "title"))
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let title = task_title.unwrap_or_else(|| bot_name.clone());
        let messages = match store.active_path(thread_id) {
            Ok(list) => list,
            Err(err) => return failed(err),
        };
        (title, bot_name, messages)
    };
    let filename = export_filename(&title);
    if format == "json" {
        let slim: Vec<Value> = messages
            .into_iter()
            .map(|mut msg| {
                msg.shift_remove("png");
                msg.shift_remove("mime");
                Value::Object(msg)
            })
            .collect();
        let mut payload = Map::new();
        payload.insert("name".to_owned(), Value::String(title));
        payload.insert("threadId".to_owned(), Value::String(thread_id.to_owned()));
        payload.insert("messages".to_owned(), Value::Array(slim));
        let body = stringify_pretty(&Value::Object(payload));
        return Answer::Bytes {
            status: 200,
            headers: vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                (
                    "content-disposition".to_owned(),
                    format!("attachment; filename=\"{filename}.json\""),
                ),
            ],
            body: body.into_bytes(),
        };
    }

    let person_name = app.person_name();
    let user_name = person_name
        .as_deref()
        .map(auth_rs::js::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("User");
    let mut lines: Vec<String> = vec![format!("# {title}"), String::new()];
    for msg in &messages {
        let role = get_str(msg, "role").unwrap_or("");
        let kind = get_str(msg, "kind").unwrap_or("");
        let who = if role == "user" {
            let sent_by = speaker_of(user_name, msg);
            if get_str(msg, "via") == Some("api") {
                format!("{sent_by} (via the local API)")
            } else {
                sent_by.to_owned()
            }
        } else {
            msg.get("from")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(if bot_name.is_empty() {
                    "Bot"
                } else {
                    bot_name.as_str()
                })
                .to_owned()
        };
        if matches!(kind, "text" | "widget" | "app")
            && let Some(text) = get_str(msg, "text").filter(|s| !s.is_empty())
        {
            lines.push(format!("**{who}:**"));
            lines.push(String::new());
            lines.push(text.to_owned());
            lines.push(String::new());
        } else if kind == "activity"
            && let Some(tool) = msg.get("tool").and_then(Value::as_object)
        {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
            lines.push(format!("> {name}"));
            lines.push(String::new());
        } else if kind == "screen" {
            lines.push("> [screen capture]".to_owned());
            lines.push(String::new());
        } else if kind == "options"
            && let Some(card) = msg.get("card").and_then(Value::as_object)
        {
            let card_title = card.get("title").and_then(Value::as_str).unwrap_or("");
            let answered = card
                .get("answered")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            if let Some(ans) = answered {
                lines.push(format!("> {card_title} — answered: {ans}"));
            } else {
                lines.push(format!("> {card_title}"));
            }
            lines.push(String::new());
        }
    }
    Answer::Bytes {
        status: 200,
        headers: vec![
            (
                "content-type".to_owned(),
                "text/markdown; charset=utf-8".to_owned(),
            ),
            (
                "content-disposition".to_owned(),
                format!("attachment; filename=\"{filename}.md\""),
            ),
        ],
        body: lines.join("\n").into_bytes(),
    }
}

fn get_message_image(app: &App, _request: Incoming<'_>, params: &[&str]) -> Answer {
    let thread_id = params[0];
    let message_id = params[1];
    let (png, mime) = {
        let mut store = app.store();
        if store.bot_by_thread(thread_id).is_none() {
            return refuse(404, "no such conversation");
        }
        let messages = match store.messages_for(thread_id) {
            Ok(m) => m,
            Err(err) => return failed(err),
        };
        let Some(msg) = messages
            .iter()
            .find(|m| get_str(m, "id") == Some(message_id))
        else {
            return refuse(404, "no image on that message");
        };
        let Some(png) = get_str(msg, "png").filter(|s| !s.is_empty()) else {
            return refuse(404, "no image on that message");
        };
        let mime = get_str(msg, "mime")
            .filter(|s| !s.is_empty())
            .unwrap_or("image/png")
            .to_owned();
        (png.to_owned(), mime)
    };
    let bytes = decode_base64_lenient(&png);
    Answer::Bytes {
        status: 200,
        headers: vec![
            ("content-type".to_owned(), mime),
            ("content-length".to_owned(), bytes.len().to_string()),
            ("cache-control".to_owned(), "private, no-store".to_owned()),
        ],
        body: bytes,
    }
}

fn get_message_tool(app: &App, _request: Incoming<'_>, params: &[&str]) -> Answer {
    let thread_id = params[0];
    let message_id = params[1];
    let output = {
        let store = app.store();
        if store.bot_by_thread(thread_id).is_none() {
            return json_answer(
                404,
                json!({
                    "error": "no such conversation",
                    "errorKey": "serverError.chat.missingConversation",
                }),
            );
        }
        let msg = match store.read_message(thread_id, message_id) {
            Ok(Some(m)) => m,
            Ok(None) => return refuse(404, "no tool output on that message"),
            Err(err) => return failed(err),
        };
        let Some(out) = msg
            .get("tool")
            .and_then(Value::as_object)
            .and_then(|tool| get(tool, "output"))
            .cloned()
        else {
            return refuse(404, "no tool output on that message");
        };
        out
    };
    json_answer(200, json!({ "output": output }))
}

fn message_file_roots_for_thread(
    app: &App,
    store: &crate::store::Store,
    sender_id: &str,
    thread_id: &str,
) -> Vec<PathBuf> {
    let mut pinned_cwd: Option<Option<&str>> = None;
    let mut configured_cwd: Option<&str> = None;
    if let Some(direct_bot) = store.bot_by_thread(thread_id) {
        let direct_id = get_str(direct_bot, "id").unwrap_or("");
        if let Some(task) = store.task_by_thread(direct_id, thread_id)
            && let Some(cwd_val) = task.get("cwd")
        {
            pinned_cwd = Some(cwd_val.as_str());
        }
        configured_cwd = get_str(direct_bot, "cwd");
    }
    let sender_workspace = crate::workspace::workspace_dir(app.data_dir(), sender_id);
    message_file_roots(
        &sender_workspace,
        app.attachments().attachments_dir(),
        pinned_cwd,
        configured_cwd,
    )
}

fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        let safe = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if safe {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn msg_file_error_answer(err: MessageFileError) -> Answer {
    Answer::Json(err.status, stringify_raw(&err.to_json()))
}

fn handle_message_file(app: &App, request: Incoming<'_>, params: &[&str]) -> Answer {
    let thread_id = params[0];
    let message_id = params[1];
    let is_post = request.method == "POST";
    let streams_message_image = !is_post && param(request.query, "preview").as_deref() == Some("1");
    let media_id = if !is_post && !streams_message_image {
        param(request.query, "media").filter(|s| !s.is_empty())
    } else {
        None
    };
    if !is_post && !streams_message_image && media_id.is_none() {
        return refuse(
            404,
            &format!("no route: {} {}", request.method, request.path),
        );
    }
    if is_post
        && !request
            .content_type
            .as_deref()
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/json"))
    {
        return refuse(415, "content-type must be application/json");
    }

    let (direct_bot_id, message, thread_messages) = {
        let mut store = app.store();
        let Some(bot) = store.bot_by_thread(thread_id) else {
            return refuse(404, "no such conversation");
        };
        let bot_id = get_str(bot, "id").unwrap_or("").to_owned();
        let messages = match store.messages_for(thread_id) {
            Ok(list) => list.clone(),
            Err(err) => return failed(err),
        };
        let Some(found) = messages
            .iter()
            .find(|m| get_str(m, "id") == Some(message_id))
            .cloned()
        else {
            return refuse(404, "no such message");
        };
        (bot_id, found, messages)
    };

    let kind = get_str(&message, "kind").unwrap_or("");
    let attachments_only = kind != "text";
    let attachments = message
        .get("attachments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let message_text = get_str(&message, "text").unwrap_or("");
    if (attachments_only && attachments.is_empty())
        || (message_text.is_empty() && attachments.is_empty())
    {
        return refuse(403, "that message does not share this file");
    }

    let viewer_key = media_viewer_key(&request);
    let media_grant: Option<MessageMediaGrant> = if let Some(ref mid) = media_id {
        let grant = app
            .media_links()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .use_grant(mid, thread_id, message_id, &viewer_key);
        if grant.is_none() {
            return json_answer(
                404,
                json!({
                    "error": "that video link has expired",
                    "code": "media_link_expired",
                }),
            );
        }
        grant
    } else {
        None
    };

    let body: Option<Value> = if is_post {
        match read_body(request.body_slice()) {
            Ok(v) => Some(v),
            Err(ans) => return ans,
        }
    } else {
        None
    };

    let asks_media_link = body
        .as_ref()
        .and_then(|b| b.get("media"))
        .and_then(Value::as_bool)
        == Some(true);

    let href: String = if let Some(ref grant) = media_grant {
        grant.path.clone()
    } else if is_post {
        body.as_ref()
            .and_then(|b| b.get("path"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    } else {
        let raw_ref = param(request.query, "ref");
        let Some(ref_str) = raw_ref
            .as_deref()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        else {
            return refuse(400, "ref must identify a rendered image");
        };
        // In JS `Number(rawReference)` succeeds for any `/^\d+$/` (even > usize::MAX) and
        // `messageImageTargetAt` returns `null`, which then fails at `if (!href)` with
        // `400 {"error":"path is required"}` (`server/routes/threads.ts:230-238`).
        ref_str
            .parse::<usize>()
            .ok()
            .and_then(|offset| message_image_target_at(message_text, offset))
            .unwrap_or_default()
    };
    if href.is_empty() {
        return refuse(400, "path is required");
    }

    let role = get_str(&message, "role").unwrap_or("");
    let bot_attachment = if role == "bot" {
        attachments.iter().find_map(|a| {
            let obj = a.as_object()?;
            (obj.get("path").and_then(Value::as_str) == Some(href.as_str())).then_some(obj)
        })
    } else {
        None
    };
    if attachments_only && bot_attachment.is_none() {
        return refuse(403, "that message does not share this file");
    }

    let mut download_name: Option<String>;
    let roots: Vec<PathBuf>;
    if role == "user" {
        download_name = message_attachment_name(message_text, &href);
        if download_name.is_none() {
            return refuse(403, "that message does not share this file");
        }
        roots = vec![app.attachments().attachments_dir().to_path_buf()];
    } else if let Some(att) = bot_attachment {
        download_name = if att.get("kind").and_then(Value::as_str) == Some("file") {
            att.get("name").and_then(Value::as_str).map(str::to_owned)
        } else {
            None
        };
        roots = vec![app.attachments().attachments_dir().to_path_buf()];
    } else {
        if !message_references_file(message_text, &href) {
            return refuse(403, "that bot message does not link to this file");
        }
        let sender_id = if !direct_bot_id.is_empty() {
            direct_bot_id.as_str()
        } else if let Some(from_id) = message
            .get("from")
            .and_then(|f| f.get("botId"))
            .and_then(Value::as_str)
        {
            from_id
        } else {
            return refuse(403, "the file's bot author could not be verified");
        };
        download_name = None;
        let store = app.store();
        let mut combined = message_file_roots_for_thread(app, &store, sender_id, thread_id);
        if let Some(run_thread) = message
            .get("automation")
            .and_then(|a| a.get("executionThreadId"))
            .and_then(Value::as_str)
            && store
                .bot_by_thread(run_thread)
                .and_then(|b| get_str(b, "id"))
                == Some(sender_id)
        {
            for root in message_file_roots_for_thread(app, &store, sender_id, run_thread) {
                if !combined.contains(&root) {
                    combined.push(root);
                }
            }
        }
        roots = combined;
    }

    let folder_entry: Option<String> = if let Some(ref grant) = media_grant {
        grant.entry.clone()
    } else if is_post {
        match body.as_ref().and_then(|b| b.get("entry")) {
            None => None,
            Some(val) => match message_folder_entry_name(val) {
                Some(name) => Some(name),
                None => return refuse(400, "entry must be one file name"),
            },
        }
    } else {
        None
    };

    let max_bytes = if streams_message_image {
        MESSAGE_FILE_MAX_BYTES
    } else {
        MESSAGE_FILE_DOWNLOAD_MAX_BYTES
    };

    let mut kept_header = false;
    let kept_path = if role == "user" && folder_entry.is_none() {
        app.attachments().kept_original(&href)
    } else {
        None
    };

    let open_result = if let Some(ref entry) = folder_entry {
        open_message_folder_entry(&href, entry, &roots, max_bytes)
    } else if let Some(ref kept) = kept_path {
        let kept_str = kept.to_string_lossy();
        let kept_roots = vec![app.attachments().kept_originals_dir().to_path_buf()];
        let res = open_message_file(&kept_str, &kept_roots, max_bytes);
        if res.is_ok() {
            kept_header = true;
        }
        res
    } else {
        open_message_file(&href, &roots, max_bytes)
    };

    let mut opened = match open_result {
        Ok(file) => file,
        Err(err) => {
            let name = if role == "bot"
                && bot_attachment.is_none()
                && folder_entry.is_none()
                && (err.code == Some("outside_workspace") || err.status == 404)
            {
                referenced_file_name(&href)
            } else {
                None
            };
            let copy = name
                .as_deref()
                .and_then(|n| delivered_copy(&thread_messages, &message, n, Some(&href)));
            if let Some(copy) = copy {
                let att_roots = vec![app.attachments().attachments_dir().to_path_buf()];
                match open_message_file(&copy.path, &att_roots, max_bytes) {
                    Ok(file) => {
                        download_name = copy.name;
                        file
                    }
                    Err(copy_err) => return msg_file_error_answer(copy_err),
                }
            } else if body
                .as_ref()
                .and_then(|b| b.get("listFolder"))
                .and_then(Value::as_bool)
                == Some(true)
                && folder_entry.is_none()
                && err.code == Some("directory")
            {
                match list_message_folder(&href, &roots) {
                    Ok(listing) => {
                        let json_text = stringify_raw(&folder_listing_json(&listing));
                        return Answer::Bytes {
                            status: 200,
                            headers: vec![
                                ("x-openmausbot-folder".to_owned(), "1".to_owned()),
                                ("cache-control".to_owned(), "private, no-store".to_owned()),
                                ("content-type".to_owned(), "application/json".to_owned()),
                            ],
                            body: json_text.into_bytes(),
                        };
                    }
                    Err(list_err) => return msg_file_error_answer(list_err),
                }
            } else {
                return msg_file_error_answer(err);
            }
        }
    };

    let bot_att_is_image = bot_attachment
        .and_then(|a| a.get("kind"))
        .and_then(Value::as_str)
        == Some("image");
    if (streams_message_image || bot_att_is_image) && !opened.mime.starts_with("image/") {
        return refuse(415, "only images can be previewed here");
    }
    if (asks_media_link || media_grant.is_some()) && !is_streamable_media_mime(opened.mime) {
        return refuse(415, "only videos and audio can be played here");
    }
    if asks_media_link {
        let id = match app
            .media_links()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .try_issue(
                MessageMediaGrant {
                    thread_id: thread_id.to_owned(),
                    message_id: message_id.to_owned(),
                    path: href,
                    entry: folder_entry,
                },
                &viewer_key,
            ) {
            Ok(id) => id,
            Err(error) => return failed(error),
        };
        let url = format!(
            "/api/threads/{}/messages/{}/file?media={id}",
            encode_uri_component(thread_id),
            encode_uri_component(message_id)
        );
        let json_text = stringify_raw(&json!({
            "url": url,
            "mime": opened.mime,
            "bytes": opened.bytes,
        }));
        return Answer::Bytes {
            status: 200,
            headers: vec![
                ("x-openmausbot-media".to_owned(), "1".to_owned()),
                ("cache-control".to_owned(), "private, no-store".to_owned()),
                ("content-type".to_owned(), "application/json".to_owned()),
            ],
            body: json_text.into_bytes(),
        };
    }

    let inline = streams_message_image || media_grant.is_some();
    let range = if media_grant.is_some() {
        capped_media_range(parse_audio_range(request.range.as_deref(), opened.bytes))
    } else {
        AudioRange::None
    };
    if range == AudioRange::Unsatisfiable {
        let mut headers = vec![
            (
                "content-range".to_owned(),
                format!("bytes */{}", opened.bytes),
            ),
            ("cache-control".to_owned(), "private, no-store".to_owned()),
            ("x-content-type-options".to_owned(), "nosniff".to_owned()),
        ];
        if kept_header {
            headers.insert(
                0,
                ("x-openmausbot-kept-original".to_owned(), "1".to_owned()),
            );
        }
        return Answer::Bytes {
            status: 416,
            headers,
            body: Vec::new(),
        };
    }

    let (status, start, len, content_range) = match range {
        AudioRange::Range { start, end } => (
            206u16,
            start,
            end.saturating_sub(start).saturating_add(1),
            Some(format!("bytes {start}-{end}/{}", opened.bytes)),
        ),
        AudioRange::None => (200u16, 0, opened.bytes, None),
        AudioRange::Unsatisfiable => unreachable!(),
    };

    let mut body = Vec::new();
    if opened.bytes > 0 && len > 0 {
        if start > 0 && opened.file.seek(SeekFrom::Start(start)).is_err() {
            return failed("failed to seek message file".to_owned());
        }
        let mut reader = opened.file.take(len);
        if let Err(err) = reader.read_to_end(&mut body) {
            return failed(err.to_string());
        }
    }

    let disposition = if media_grant.is_some() {
        message_file_disposition(
            &message_file_download_name(download_name.as_deref(), &opened.name),
            "inline",
        )
    } else if inline {
        "inline".to_owned()
    } else {
        message_file_disposition(
            &message_file_download_name(download_name.as_deref(), &opened.name),
            "attachment",
        )
    };

    let mut headers = Vec::with_capacity(14);
    if kept_header {
        headers.push(("x-openmausbot-kept-original".to_owned(), "1".to_owned()));
    }
    headers.push(("content-type".to_owned(), opened.mime.to_owned()));
    headers.push(("content-length".to_owned(), body.len().to_string()));
    if let Some(cr) = content_range {
        headers.push(("content-range".to_owned(), cr));
    }
    if media_grant.is_some() {
        headers.push(("accept-ranges".to_owned(), "bytes".to_owned()));
    }
    headers.push(("content-disposition".to_owned(), disposition));
    headers.push(("cache-control".to_owned(), "private, no-store".to_owned()));
    headers.push(("cdn-cache-control".to_owned(), "no-store".to_owned()));
    headers.push((
        "cloudflare-cdn-cache-control".to_owned(),
        "no-store".to_owned(),
    ));
    headers.push(("pragma".to_owned(), "no-cache".to_owned()));
    headers.push(("vary".to_owned(), "Authorization".to_owned()));
    headers.push(("x-content-type-options".to_owned(), "nosniff".to_owned()));
    if inline {
        headers.push((
            "cross-origin-resource-policy".to_owned(),
            "same-origin".to_owned(),
        ));
        headers.push(("referrer-policy".to_owned(), "no-referrer".to_owned()));
    }
    Answer::Bytes {
        status,
        headers,
        body,
    }
}
