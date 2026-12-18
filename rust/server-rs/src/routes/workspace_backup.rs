//! Workspace backup & restore HTTP routes (`server/workspace-backup-http.ts`,
//! `server/workspace-backup.ts`, F30):
//! - `GET /api/workspace-backup/status`
//! - `POST /api/workspace-backup/client-state`
//! - `POST /api/workspace-backup/export`
//! - `GET /api/workspace-backup/export-jobs/{id}`
//! - `POST /api/workspace-backup/export-jobs/{id}`
//! - `GET /api/workspace-backup/download/{id}`
//! - `POST /api/workspace-backup/upload`
//! - `POST /api/workspace-backup/preview`
//! - `POST /api/workspace-backup/restore`
//! - `ANY /api/workspace-backup/*` -> `404 {"error":"Unknown backup operation."}`
//!
//! Every response carries `cache-control: no-store`. Admin-only (`req.is_admin`); non-admin
//! requests return `403 {"error":"Your session changed. Reopen Backups and try again."}`.
//!
//! Ported: status reporting (including `last-restore.json` receipt read on startup), client-state
//! lookup, raw backup file uploads to `<dataDir>/.backups/uploads/<uuid>.ombbackup` (`0600`) with
//! symlink rejection, 1-hour expiry and 4-artifact cap, download serving for owned download
//! artifacts, Zod 4 request validation with exact first-issue error messages, and assigned
//! team-computer restore conflict check.
//!
//! Not ported (`Answer::NotPorted`, never approximated): streaming uploads larger than the
//! 100 MiB RAM buffer cap, creating encrypted `.ombbackup` archives (`POST /export`, async
//! `POST /export-jobs/{id}`), staging/decrypting uploaded archives (`POST /preview` on an
//! existing upload artifact), and committing staged restores (`POST /restore` on an existing
//! staged artifact).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{Map, Value, json};

use crate::js::{new_id, now_ms, stringify_raw};
use crate::memory_upkeep::json as js_json;
use crate::memory_upkeep::json::Js;
use crate::turn::App;
use crate::zod::{self, Issues};

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, DEFAULT_BODY_LIMIT_BYTES, Incoming, refuse};

pub(crate) const MAX_CLIENT_STATE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const EXPORT_BODY_LIMIT_BYTES: usize = MAX_CLIENT_STATE_BYTES + 8 * 1024;
pub(crate) const UPLOAD_BUFFER_LIMIT_BYTES: usize = crate::attachments::FILE_MAX_BYTES;

const MAX_UPLOAD_BYTES: u64 = 10 * 1024 * 1024 * 1024 + 256 * 1024 * 1024;
const EXPIRES_MS: i64 = 60 * 60_000;
const MAX_ARTIFACTS: usize = 4;

const ERR_SESSION_CHANGED: &str = "Your session changed. Reopen Backups and try again.";
const ERR_EXPIRED_OR_OTHER: &str =
    "This backup has expired or belongs to another session. Select the file again.";
const ERR_EXPORT_GONE: &str = "This backup export is no longer available. Start another export.";
const ERR_PASSWORD_SHORT: &str = "Use a password of at least 12 characters.";
const ERR_UPLOAD_TOO_LARGE: &str =
    "Select a backup containing no more than 10 GB of workspace data.";
const ERR_TOO_MANY_UPLOADS: &str = "There are already four backup files in progress. Restart or wait an hour before uploading another.";
const ERR_TOO_MANY_EXPORTS: &str = "There are already four backup files in progress. Restart or wait an hour before creating another.";
const ERR_SYMLINK: &str = "Backup storage must not be a symbolic link.";
const ERR_INCOMPLETE: &str = "The upload was incomplete. Select the file again.";
const ERR_NOT_COMPLETED: &str = "This restore has not completed. Restart OpenMausBot first.";
const ERR_DRAFTS_LIMIT: &str = "Saved drafts exceed the 2 MB backup preference limit.";
const ERR_TEAM_COMPUTERS: &str = "Unassign team computers before restoring a workspace; restored team names must not gain access to existing desktops";

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/workspace-backup/status",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("workspace-backup"), Seg::Lit("status")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.backup_status(&req)),
    },
    RouteSpec {
        label: "POST /api/workspace-backup/client-state",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("workspace-backup"), Seg::Lit("client-state")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.backup_client_state(&req)),
    },
    RouteSpec {
        label: "POST /api/workspace-backup/export",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("workspace-backup"), Seg::Lit("export")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.backup_export(&req)),
    },
    RouteSpec {
        label: "GET /api/workspace-backup/export-jobs/{id}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("workspace-backup"),
            Seg::Lit("export-jobs"),
            Seg::Id,
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.backup_export_job(&req, params[0], false)
        }),
    },
    RouteSpec {
        label: "POST /api/workspace-backup/export-jobs/{id}",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("workspace-backup"),
            Seg::Lit("export-jobs"),
            Seg::Id,
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.backup_export_job(&req, params[0], true)
        }),
    },
    RouteSpec {
        label: "GET /api/workspace-backup/download/{id}",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("workspace-backup"),
            Seg::Lit("download"),
            Seg::Id,
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.backup_download(&req, params[0])),
    },
    RouteSpec {
        label: "POST /api/workspace-backup/upload",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("workspace-backup"), Seg::Lit("upload")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.backup_upload(&req)),
    },
    RouteSpec {
        label: "POST /api/workspace-backup/preview",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("workspace-backup"), Seg::Lit("preview")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.backup_preview(&req)),
    },
    RouteSpec {
        label: "POST /api/workspace-backup/restore",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("workspace-backup"), Seg::Lit("restore")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, _| app.backup_restore(&req)),
    },
    RouteSpec {
        label: "ANY /api/workspace-backup/*",
        method: None,
        pattern: RoutePattern::Prefix("/api/workspace-backup/"),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_app, req, _| {
            if !req.is_admin {
                return backup_error(403, ERR_SESSION_CHANGED);
            }
            backup_error(404, "Unknown backup operation.")
        }),
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactKind {
    Download,
    Upload,
    Staged,
}

#[derive(Debug, Clone)]
struct BackupArtifact {
    owner: String,
    kind: ArtifactKind,
    path: Option<PathBuf>,
    expires_ms: i64,
    keep_until_expiry: bool,
    created_date: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct LastRestore {
    restored: bool,
    id: Option<String>,
    safety_copy_path: Option<String>,
    client_state: Map<String, Value>,
}

pub(crate) struct WorkspaceBackupState {
    artifacts: HashMap<String, BackupArtifact>,
    restored: LastRestore,
}

impl WorkspaceBackupState {
    pub(crate) fn open(data_dir: &Path) -> Self {
        let restored = read_last_restore(data_dir);
        reclaim_abandoned_uploads(data_dir);
        Self {
            artifacts: HashMap::new(),
            restored,
        }
    }

    fn expire(&mut self, now: i64) {
        let expired: Vec<String> = self
            .artifacts
            .iter()
            .filter(|(_, a)| a.expires_ms <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for id in expired {
            if let Some(artifact) = self.artifacts.remove(&id)
                && let Some(path) = artifact.path
            {
                let _ = fs::remove_file(path);
            }
        }
    }

    fn replace_previous(&mut self, owner: &str, kinds: &[ArtifactKind], now: i64) {
        self.expire(now);
        let to_remove: Vec<String> = self
            .artifacts
            .iter()
            .filter(|(_, a)| a.owner == owner && kinds.contains(&a.kind) && !a.keep_until_expiry)
            .map(|(k, _)| k.clone())
            .collect();
        for id in to_remove {
            if let Some(artifact) = self.artifacts.remove(&id)
                && let Some(path) = artifact.path
            {
                let _ = fs::remove_file(path);
            }
        }
    }

    fn get_owned(
        &mut self,
        id: &str,
        owner: &str,
        kind: ArtifactKind,
        now: i64,
    ) -> Option<BackupArtifact> {
        self.expire(now);
        self.artifacts
            .get(id)
            .filter(|a| a.owner == owner && a.kind == kind)
            .cloned()
    }
}

fn read_last_restore(data_dir: &Path) -> LastRestore {
    let root = data_dir.join(".backups");
    let Ok(meta) = fs::symlink_metadata(&root) else {
        return LastRestore::default();
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return LastRestore::default();
    }
    let receipt = root.join("last-restore.json");
    let Ok(rmeta) = fs::symlink_metadata(&receipt) else {
        return LastRestore::default();
    };
    if !rmeta.is_file() || rmeta.file_type().is_symlink() || rmeta.len() > 16 * 1024 * 1024 {
        return LastRestore::default();
    }
    let Ok(raw) = fs::read_to_string(&receipt) else {
        return LastRestore::default();
    };
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) else {
        return LastRestore::default();
    };
    if obj.get("restored").and_then(Value::as_bool) != Some(true) {
        return LastRestore::default();
    }
    let Some(id) = obj.get("id").and_then(Value::as_str) else {
        return LastRestore::default();
    };
    if !is_v4_uuid_lower(id) {
        return LastRestore::default();
    }
    let safety_copy_path = obj
        .get("safetyCopyPath")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let client_state = obj
        .get("clientState")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    LastRestore {
        restored: true,
        id: Some(id.to_owned()),
        safety_copy_path,
        client_state,
    }
}

fn reclaim_abandoned_uploads(data_dir: &Path) {
    let root = data_dir.join(".backups");
    let Ok(meta) = fs::symlink_metadata(&root) else {
        return;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return;
    }
    let uploads = root.join("uploads");
    let Ok(umeta) = fs::symlink_metadata(&uploads) else {
        return;
    };
    if !umeta.is_dir() || umeta.file_type().is_symlink() {
        return;
    }
    let Ok(entries) = fs::read_dir(&uploads) else {
        return;
    };
    let now = now_ms();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".ombbackup") else {
            continue;
        };
        if stem.len() != 36
            || !stem
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f' | b'-'))
        {
            continue;
        }
        let path = entry.path();
        let Ok(fmeta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !fmeta.is_file() || fmeta.file_type().is_symlink() {
            continue;
        }
        let mtime_ms = fmeta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0i64, |d| d.as_millis() as i64);
        if mtime_ms + EXPIRES_MS <= now {
            let _ = fs::remove_file(&path);
        }
    }
}

fn no_store(status: u16, body: &Value) -> Answer {
    Answer::Bytes {
        status,
        headers: vec![
            ("cache-control".into(), "no-store".into()),
            ("content-type".into(), "application/json".into()),
        ],
        body: stringify_raw(body).into_bytes(),
    }
}

fn backup_error(status: u16, message: &str) -> Answer {
    no_store(status, &json!({ "error": message }))
}

fn backup_owner(req: &Incoming<'_>) -> String {
    if req.is_paired_session {
        req.session_id
            .clone()
            .unwrap_or_else(|| "local-owner".to_owned())
    } else {
        "local-owner".to_owned()
    }
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn is_lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || matches!(b, b'a'..=b'f')
}

/// Exact Zod 4 `z.string().uuid()` matcher (`z.regexes.uuid()`):
/// `^([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-8][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}|00000000-0000-0000-0000-000000000000|ffffffff-ffff-ffff-ffff-ffffffffffff)$`
fn is_zod_uuid(s: &str) -> bool {
    if s == "00000000-0000-0000-0000-000000000000" || s == "ffffffff-ffff-ffff-ffff-ffffffffffff" {
        return true;
    }
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    if b[8] != b'-' || b[13] != b'-' || b[18] != b'-' || b[23] != b'-' {
        return false;
    }
    if !matches!(b[14], b'1'..=b'8') {
        return false;
    }
    if !matches!(b[19], b'8' | b'9' | b'a' | b'b' | b'A' | b'B') {
        return false;
    }
    for (i, &ch) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            continue;
        }
        if !is_hex(ch) {
            return false;
        }
    }
    true
}

/// Exact `ID` in `server/workspace-backup.ts:32` (lowercase UUID v4).
fn is_v4_uuid_lower(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    if b[8] != b'-' || b[13] != b'-' || b[18] != b'-' || b[23] != b'-' {
        return false;
    }
    if b[14] != b'4' || !matches!(b[19], b'8' | b'9' | b'a' | b'b') {
        return false;
    }
    for (i, &ch) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            continue;
        }
        if !is_lower_hex(ch) {
            return false;
        }
    }
    true
}

fn parse_json_body(req: &Incoming<'_>, limit: usize) -> Result<Js, Answer> {
    let slice = req.body_slice();
    if slice.exceeds(limit) {
        return Err(backup_error(413, "body too large"));
    }
    let text = String::from_utf8_lossy(slice.bytes);
    if text.is_empty() {
        return Ok(Js::Obj(Vec::new()));
    }
    js_json::parse(&text).ok_or_else(|| backup_error(400, "invalid JSON body"))
}

fn first_issue(issues: &Issues) -> Answer {
    let msg = issues
        .list
        .first()
        .map_or("Invalid backup request.", |i| i.message.as_str());
    backup_error(400, msg)
}

fn check_uuid_field(value: Option<&Js>, issues: &mut Issues) -> Option<String> {
    let Some(Js::Str(s)) = value else {
        issues.say(zod::invalid_type("string", value));
        return None;
    };
    if !is_zod_uuid(s) {
        issues.say("Invalid UUID");
        return None;
    }
    Some(s.clone())
}

fn check_password_field(value: Option<&Js>, issues: &mut Issues) -> Option<String> {
    let Some(Js::Str(s)) = value else {
        issues.say(zod::invalid_type("string", value));
        return None;
    };
    let len = zod::code_points(s);
    if len < 12 {
        issues.say(ERR_PASSWORD_SHORT);
    }
    if len > 1024 {
        issues.say(zod::too_big("string", 1024.0, true));
    }
    Some(s.clone())
}

fn validate_export_body(req: &Incoming<'_>) -> Result<(), Answer> {
    let raw = parse_json_body(req, EXPORT_BODY_LIMIT_BYTES)?;
    let mut issues = Issues::new();
    let Js::Obj(entries) = &raw else {
        issues.say(zod::invalid_type("object", Some(&raw)));
        return Err(first_issue(&issues));
    };
    issues.at("password", |i| {
        check_password_field(zod::own(entries, "password"), i);
    });
    let mut client_state_map = Map::new();
    if let Some(cs) = zod::own(entries, "clientState") {
        issues.at("clientState", |i| {
            let Js::Obj(cs_entries) = cs else {
                i.say(zod::invalid_type("record", Some(cs)));
                return;
            };
            for key in zod::keys(cs_entries) {
                if key == "__proto__" {
                    continue;
                }
                let val = zod::own(cs_entries, key);
                i.at(key, |vi| match val {
                    Some(Js::Str(s)) => {
                        client_state_map.insert(key.to_owned(), Value::String(s.clone()));
                    }
                    _ => {
                        vi.say(zod::invalid_type("string", val));
                    }
                });
            }
        });
    }
    if !issues.list.is_empty() {
        return Err(first_issue(&issues));
    }
    let serialized_len = stringify_raw(&Value::Object(client_state_map)).len();
    if serialized_len > MAX_CLIENT_STATE_BYTES {
        return Err(backup_error(413, ERR_DRAFTS_LIMIT));
    }
    Ok(())
}

/// Parses `Number(req.headers["content-length"])` as a positive safe integer `<= MAX_UPLOAD_BYTES`.
fn parse_upload_content_length(header: Option<&str>) -> Option<u64> {
    let raw = header?.trim();
    if raw.is_empty() {
        return None;
    }
    let n: f64 = raw.parse().ok()?;
    if !n.is_finite() || n.fract() != 0.0 || n <= 0.0 || n > zod::MAX_SAFE_INTEGER {
        return None;
    }
    let len = n as u64;
    (len <= MAX_UPLOAD_BYTES).then_some(len)
}

fn ensure_private_dir(path: &Path) -> Result<(), Answer> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(backup_error(400, ERR_SYMLINK));
        }
        if !meta.is_dir() {
            return Err(backup_error(400, ERR_SYMLINK));
        }
        return Ok(());
    }
    fs::create_dir_all(path).map_err(|e| backup_error(400, &e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    let meta = fs::symlink_metadata(path).map_err(|e| backup_error(400, &e.to_string()))?;
    if meta.file_type().is_symlink() {
        return Err(backup_error(400, ERR_SYMLINK));
    }
    Ok(())
}

fn has_assigned_team_computer(data_dir: &Path) -> bool {
    let path = data_dir.join("team-computers.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let list = val
        .as_array()
        .or_else(|| val.get("computers").and_then(Value::as_array));
    list.is_some_and(|items| {
        items
            .iter()
            .any(|item| item.get("section").is_some_and(|s| !s.is_null()))
    })
}

impl App {
    fn backup_status(&self, req: &Incoming<'_>) -> Answer {
        if !req.is_admin {
            return backup_error(403, ERR_SESSION_CHANGED);
        }
        let state = self.workspace_backup();
        let last_restore_id = if state.restored.restored {
            state.restored.id.clone()
        } else {
            None
        };
        let safety_copy_path = state.restored.safety_copy_path.clone();
        no_store(
            200,
            &json!({
                "busy": false,
                "pendingRestore": false,
                "lastRestoreId": last_restore_id,
                "safetyCopyPath": safety_copy_path,
            }),
        )
    }

    fn backup_client_state(&self, req: &Incoming<'_>) -> Answer {
        if !req.is_admin {
            return backup_error(403, ERR_SESSION_CHANGED);
        }
        let raw = match parse_json_body(req, DEFAULT_BODY_LIMIT_BYTES) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        let mut issues = Issues::new();
        let Js::Obj(entries) = &raw else {
            issues.say(zod::invalid_type("object", Some(&raw)));
            return first_issue(&issues);
        };
        let restore_id = issues.at("restoreId", |i| {
            check_uuid_field(zod::own(entries, "restoreId"), i)
        });
        if !issues.list.is_empty() {
            return first_issue(&issues);
        }
        let state = self.workspace_backup();
        if !state.restored.restored || state.restored.id.as_deref() != restore_id.as_deref() {
            return backup_error(409, ERR_NOT_COMPLETED);
        }
        no_store(
            200,
            &json!({ "clientState": Value::Object(state.restored.client_state.clone()) }),
        )
    }

    fn backup_export(&self, req: &Incoming<'_>) -> Answer {
        if !req.is_admin {
            return backup_error(403, ERR_SESSION_CHANGED);
        }
        if let Err(ans) = validate_export_body(req) {
            return ans;
        }
        let owner = backup_owner(req);
        let now = now_ms();
        let mut state = self.workspace_backup();
        state.replace_previous(&owner, &[ArtifactKind::Download], now);
        if state.artifacts.len() >= MAX_ARTIFACTS {
            return backup_error(409, ERR_TOO_MANY_EXPORTS);
        }
        Answer::NotPorted("encrypted workspace backup archive creation (F30)".into())
    }

    fn backup_export_job(&self, req: &Incoming<'_>, raw_id: &str, is_post: bool) -> Answer {
        if !req.is_admin {
            return backup_error(403, ERR_SESSION_CHANGED);
        }
        if !is_zod_uuid(raw_id) {
            return backup_error(400, "Invalid UUID");
        }
        if is_post {
            if let Err(ans) = validate_export_body(req) {
                return ans;
            }
            return Answer::NotPorted("async workspace backup export job (F30)".into());
        }
        backup_error(404, ERR_EXPORT_GONE)
    }

    fn backup_download(&self, req: &Incoming<'_>, id: &str) -> Answer {
        if !req.is_admin {
            return backup_error(403, ERR_SESSION_CHANGED);
        }
        let owner = backup_owner(req);
        let now = now_ms();
        let artifact = {
            let mut state = self.workspace_backup();
            state.get_owned(id, &owner, ArtifactKind::Download, now)
        };
        let Some(artifact) = artifact else {
            return backup_error(404, ERR_EXPIRED_OR_OTHER);
        };
        let Some(path) = artifact.path else {
            return backup_error(404, ERR_EXPIRED_OR_OTHER);
        };
        let Ok(bytes) = fs::read(&path) else {
            return backup_error(404, ERR_EXPIRED_OR_OTHER);
        };
        let date = artifact.created_date.as_deref().unwrap_or("backup");
        Answer::Bytes {
            status: 200,
            headers: vec![
                ("cache-control".into(), "no-store".into()),
                ("content-type".into(), "application/octet-stream".into()),
                ("content-length".into(), bytes.len().to_string()),
                (
                    "content-disposition".into(),
                    format!("attachment; filename=\"OpenMausBot-{date}.ombbackup\""),
                ),
                ("x-content-type-options".into(), "nosniff".into()),
            ],
            body: bytes,
        }
    }

    fn backup_upload(&self, req: &Incoming<'_>) -> Answer {
        if !req.is_admin {
            return backup_error(403, ERR_SESSION_CHANGED);
        }
        let Some(expected_len) = parse_upload_content_length(req.content_length.as_deref()) else {
            return backup_error(413, ERR_UPLOAD_TOO_LARGE);
        };
        if req.body_too_large {
            return Answer::NotPorted(
                "streaming workspace backup upload larger than 100 MiB (F30)".into(),
            );
        }
        let owner = backup_owner(req);
        let now = now_ms();
        let mut state = self.workspace_backup();
        state.replace_previous(&owner, &[ArtifactKind::Upload, ArtifactKind::Staged], now);
        if state.artifacts.len() >= MAX_ARTIFACTS {
            return backup_error(409, ERR_TOO_MANY_UPLOADS);
        }
        let root = self.data_dir().join(".backups");
        if let Err(ans) = ensure_private_dir(&root) {
            return ans;
        }
        let uploads_dir = root.join("uploads");
        if let Err(ans) = ensure_private_dir(&uploads_dir) {
            return ans;
        }
        let id = new_id();
        let file_path = uploads_dir.join(format!("{id}.ombbackup"));
        if req.body.len() as u64 != expected_len {
            return backup_error(400, ERR_INCOMPLETE);
        }
        let write_result = (|| -> std::io::Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&file_path)?;
            f.write_all(req.body)?;
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = fs::remove_file(&file_path);
            return backup_error(400, &err.to_string());
        }
        state.artifacts.insert(
            id.clone(),
            BackupArtifact {
                owner,
                kind: ArtifactKind::Upload,
                path: Some(file_path),
                expires_ms: now + EXPIRES_MS,
                keep_until_expiry: false,
                created_date: None,
            },
        );
        no_store(200, &json!({ "id": id }))
    }

    fn backup_preview(&self, req: &Incoming<'_>) -> Answer {
        if !req.is_admin {
            return backup_error(403, ERR_SESSION_CHANGED);
        }
        let raw = match parse_json_body(req, DEFAULT_BODY_LIMIT_BYTES) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        let mut issues = Issues::new();
        let Js::Obj(entries) = &raw else {
            issues.say(zod::invalid_type("object", Some(&raw)));
            return first_issue(&issues);
        };
        let id = issues.at("id", |i| check_uuid_field(zod::own(entries, "id"), i));
        issues.at("password", |i| {
            check_password_field(zod::own(entries, "password"), i);
        });
        if !issues.list.is_empty() {
            return first_issue(&issues);
        }
        let owner = backup_owner(req);
        let now = now_ms();
        let id = id.unwrap_or_default();
        let mut state = self.workspace_backup();
        if state
            .get_owned(&id, &owner, ArtifactKind::Upload, now)
            .is_none()
        {
            return backup_error(404, ERR_EXPIRED_OR_OTHER);
        }
        Answer::NotPorted("encrypted workspace backup preview/staging (F30)".into())
    }

    fn backup_restore(&self, req: &Incoming<'_>) -> Answer {
        if has_assigned_team_computer(self.data_dir()) {
            return refuse(409, ERR_TEAM_COMPUTERS);
        }
        if !req.is_admin {
            return backup_error(403, ERR_SESSION_CHANGED);
        }
        let raw = match parse_json_body(req, DEFAULT_BODY_LIMIT_BYTES) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        let mut issues = Issues::new();
        let Js::Obj(entries) = &raw else {
            issues.say(zod::invalid_type("object", Some(&raw)));
            return first_issue(&issues);
        };
        let id = issues.at("id", |i| check_uuid_field(zod::own(entries, "id"), i));
        issues.at("confirmation", |i| {
            let val = zod::own(entries, "confirmation");
            if !matches!(val, Some(Js::Str(s)) if s == "REPLACE") {
                i.say(zod::invalid_option(&["REPLACE"]));
            }
        });
        if !issues.list.is_empty() {
            return first_issue(&issues);
        }
        let owner = backup_owner(req);
        let now = now_ms();
        let id = id.unwrap_or_default();
        let mut state = self.workspace_backup();
        if state
            .get_owned(&id, &owner, ArtifactKind::Staged, now)
            .is_none()
        {
            return backup_error(404, ERR_EXPIRED_OR_OTHER);
        }
        Answer::NotPorted("workspace backup restore commit (F30)".into())
    }
}
