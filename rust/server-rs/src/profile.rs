//! A bot's profile as `PATCH /api/bots/{id}` and `PATCH /api/bots/{id}/profile` change it:
//! all 15 fields of `profilePatchSchema` (`server/bot-profile.ts`), `profileRevision`
//! (`server/profile-revision.ts`), `SOUL.md` drift (`server/bot-folder.ts`), and the history
//! each change leaves (`server/profile-versions.ts`, `bots/<id>/history.ndjson`).

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use openmausbot_storage::js::JsString;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::js::{
    Obj, get, get_str, new_id, now_ms, stringify, stringify_raw, trim, undefined, utf16_len,
};
use crate::memory_journal::{DIFF_CAP, unified_diff};
use crate::redact::redact_secrets_in_text;
use crate::store::{soul_hash, write_atomic_mode};

/// `profilePatchSchema`'s fields, in its order. A body with one this port does not take is not
/// read here at all.
pub const SCHEMA_FIELDS: [&str; 15] = [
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
];

/// The schema fields this port takes (all 15 fields of `profilePatchSchema`).
pub const PORTED_FIELDS: [&str; 15] = SCHEMA_FIELDS;

/// `BOT_AVATAR_CROPS`.
pub const BOT_AVATAR_CROPS: [&str; 4] = ["mascot", "circle", "rounded", "square"];

/// `REPLY_STYLES`.
pub const REPLY_STYLES: [&str; 2] = ["default", "conversational"];

/// `BOT_PROFILE_LIMITS.soul`, in UTF-8 bytes.
pub const SOUL_MAX_BYTES: usize = 24_000;

/// `MAX_HISTORY_READ_BYTES`.
const MAX_HISTORY_READ_BYTES: u64 = 8 * 1024 * 1024;

/// `botAvatarUrlSchema`: `/api/attachments/<alnum-or-dash>.(png|jpg|gif|webp)`.
pub fn is_valid_bot_avatar_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("/api/attachments/") else {
        return false;
    };
    let Some((stem, ext)) = rest.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && matches!(ext, "png" | "jpg" | "gif" | "webp")
}

/// `BOT_BODY_IDS`: the mascot bodies, then the carved ones.
const BOT_BODY_IDS: [&str; 30] = [
    "cursor", "blob", "circle", "squircle", "capsule", "drop", "shield", "hexagon", "diamond",
    "star", "pumpkin", "ghost", "witch", "bat", "cat", "skull", "monster", "mummy", "vampire",
    "spider", "rocket", "anaar", "chakri", "sparkler", "bomb", "laddu", "chakli", "jalebi",
    "katli", "karanji",
];

/// `fitsOnOneLine`: nothing that breaks out of one quoted line.
pub fn fits_on_one_line(value: &str) -> bool {
    value.encode_utf16().all(|code| {
        !(code < 0x20 || (0x7f..=0x9f).contains(&code) || code == 0x2028 || code == 0x2029)
    })
}

/// "a, b, or c".
pub fn one_of(options: &[&str]) -> String {
    match options.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{}, or {last}", rest.join(", ")),
        Some((last, _)) => (*last).to_owned(),
        None => String::new(),
    }
}

/// `parseBotProfilePatch(body, false)`.
pub fn parse_profile_patch(body: &Obj) -> Result<Obj, String> {
    parse_profile_patch_opts(body, false)
}

/// `parseBotProfilePatch(body, strict)` (`server/bot-profile.ts:108-134`):
/// in strict mode any unknown key fails first (matching `issues.find(code === "unrecognized_keys")`);
/// otherwise fields are checked in `SCHEMA_FIELDS` order.
pub fn parse_profile_patch_opts(body: &Obj, strict: bool) -> Result<Obj, String> {
    if strict {
        for key in body.keys() {
            if !SCHEMA_FIELDS.contains(&key.as_str()) {
                return Err(format!("unsupported profile field: {key}"));
            }
        }
    }
    let mut patch = Obj::new();
    for field in SCHEMA_FIELDS {
        let Some(value) = body.get(field) else {
            continue;
        };
        match field {
            "name" | "title" | "description" => {
                let Some(text) = value.as_str() else {
                    return Err(format!("{field} must be a string"));
                };
                let max = match field {
                    "name" => 100,
                    "title" => 200,
                    _ => 4000,
                };
                if utf16_len(text) > max {
                    return Err(format!("{field} must be at most {max} characters"));
                }
                if field == "name" && trim(text).is_empty() {
                    return Err("name must not be empty".to_owned());
                }
                if field != "description" && !fits_on_one_line(text) {
                    return Err(format!("{field} must fit on one line"));
                }
                patch.insert(field.to_owned(), value.clone());
            }
            "soul" => {
                let Some(text) = value.as_str() else {
                    return Err("soul must be a string".to_owned());
                };
                if text.len() > SOUL_MAX_BYTES {
                    return Err("standing instructions must be at most 24000 bytes".to_owned());
                }
                patch.insert(field.to_owned(), value.clone());
            }
            "notifications" | "speakReplies" => {
                if !value.is_boolean() {
                    return Err(format!("{field} must be true or false"));
                }
                patch.insert(field.to_owned(), value.clone());
            }
            "avatarUrl" => match value {
                Value::Null => {
                    patch.insert("avatarUrl".into(), undefined());
                }
                Value::String(s) if s.is_empty() => {
                    patch.insert("avatarUrl".into(), undefined());
                }
                Value::String(s) if is_valid_bot_avatar_url(s) => {
                    patch.insert("avatarUrl".into(), Value::String(s.clone()));
                }
                Value::String(_) => {
                    return Err("must be a stored PNG, JPEG, GIF, or WebP attachment".to_owned());
                }
                _ => {
                    return Err(
                        "avatarUrl must be a stored PNG, JPEG, GIF, or WebP attachment".to_owned(),
                    );
                }
            },
            "avatarCrop" => {
                if !value
                    .as_str()
                    .is_some_and(|c| BOT_AVATAR_CROPS.contains(&c))
                {
                    return Err(format!("avatarCrop must be {}", one_of(&BOT_AVATAR_CROPS)));
                }
                patch.insert(field.to_owned(), value.clone());
            }
            "avatarZoom" => {
                let Some(n) = value.as_f64().filter(|n| n.is_finite()) else {
                    return Err("avatarZoom must be a number from 1 to 3".to_owned());
                };
                if n < 1.0 {
                    return Err("Too small: expected number to be >=1".to_owned());
                }
                if n > 3.0 {
                    return Err("Too big: expected number to be <=3".to_owned());
                }
                patch.insert(field.to_owned(), value.clone());
            }
            "avatarFocusX" | "avatarFocusY" => {
                let Some(n) = value.as_f64().filter(|n| n.is_finite()) else {
                    return Err(format!("{field} must be a number from 0 to 1"));
                };
                if n < 0.0 {
                    return Err("Too small: expected number to be >=0".to_owned());
                }
                if n > 1.0 {
                    return Err("Too big: expected number to be <=1".to_owned());
                }
                patch.insert(field.to_owned(), value.clone());
            }
            "mascotBody" => {
                if !value.as_str().is_some_and(|id| BOT_BODY_IDS.contains(&id)) {
                    return Err(format!("mascotBody must be {}", one_of(&BOT_BODY_IDS)));
                }
                patch.insert(field.to_owned(), value.clone());
            }
            "mascotFaceColor" => {
                if !(value.is_null() || matches!(value.as_str(), Some("white" | "black"))) {
                    return Err("mascotFaceColor must be white, black, or null".to_owned());
                }
                patch.insert(field.to_owned(), value.clone());
            }
            "voice" => {
                let Some(text) = value.as_str() else {
                    return Err("voice must be a string".to_owned());
                };
                if utf16_len(text) > 200 {
                    return Err("voice must be at most 200 characters".to_owned());
                }
                patch.insert(field.to_owned(), value.clone());
            }
            "replyStyle" => {
                if !value.as_str().is_some_and(|s| REPLY_STYLES.contains(&s)) {
                    return Err("replyStyle must be default or conversational".to_owned());
                }
                patch.insert(field.to_owned(), value.clone());
            }
            _ => {}
        }
    }
    Ok(patch)
}

/// `profileRevision(bot)` (`server/profile-revision.ts:19-26`).
pub fn profile_revision(bot: &Obj) -> String {
    let mut payload = profile_snapshot(bot);
    payload.insert(
        "lastProfileRequestId".into(),
        json!(get_str(bot, "lastProfileRequestId").unwrap_or("")),
    );
    let raw = stringify_raw(&Value::Object(payload));
    Sha256::digest(raw.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn soul_file_path(data_dir: &Path, bot_id: &str) -> PathBuf {
    data_dir.join("bots").join(bot_id).join("SOUL.md")
}

pub fn write_soul_mirror(data_dir: &Path, bot_id: &str, soul: &str) -> Result<(), String> {
    write_atomic_mode(&soul_file_path(data_dir, bot_id), soul, 0o600)
}

pub enum SoulDrift {
    Clean,
    Drifted(String),
}

/// `readSoulDrift(botId, soul, hash)` (`server/bot-folder.ts:36-61`).
pub fn read_soul_drift(
    data_dir: &Path,
    bot_id: &str,
    soul: &str,
    hash: &str,
) -> Result<SoulDrift, (u16, String)> {
    let file = soul_file_path(data_dir, bot_id);
    let mut handle = match std::fs::File::open(&file) {
        Ok(f) => f,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            write_soul_mirror(data_dir, bot_id, soul).map_err(|e| (500, e))?;
            return Ok(SoulDrift::Clean);
        }
        Err(error) => return Err((500, error.to_string())),
    };
    let mut buf = vec![0u8; SOUL_MAX_BYTES + 1];
    let mut length = 0usize;
    while length < buf.len() {
        match handle.read(&mut buf[length..]) {
            Ok(0) => break,
            Ok(n) => length += n,
            Err(error) => return Err((500, error.to_string())),
        }
    }
    if length > SOUL_MAX_BYTES {
        return Err((
            400,
            "SOUL.md exceeds 24000 bytes; shorten it in your editor".to_owned(),
        ));
    }
    let file_text = String::from_utf8_lossy(&buf[..length]).into_owned();
    if soul_hash(&file_text) == hash {
        Ok(SoulDrift::Clean)
    } else {
        Ok(SoulDrift::Drifted(file_text))
    }
}

/// `PROFILE_REQUEST_FIELDS`: what the history follows.
const HISTORY_FIELDS: [&str; 7] = [
    "name",
    "title",
    "description",
    "soul",
    "cwd",
    "notifications",
    "speakReplies",
];

/// `profileSnapshot`: the followed fields as the history and revision hash compare them
/// (`server/profile-revision.ts:5-17`). `name`/`title`/`description` omit absent keys just as
/// JS `JSON.stringify` drops `undefined` properties, while `soul`/`cwd` default to `""`.
pub fn profile_snapshot(bot: &Obj) -> Obj {
    let flag =
        |key: &str, unset: bool| json!(get(bot, key).and_then(Value::as_bool).unwrap_or(unset));
    let mut snapshot = Obj::new();
    for field in ["name", "title", "description"] {
        if let Some(val) = get(bot, field) {
            snapshot.insert(field.to_owned(), val.clone());
        }
    }
    for field in ["soul", "cwd"] {
        snapshot.insert(field.to_owned(), json!(get_str(bot, field).unwrap_or("")));
    }
    snapshot.insert("notifications".into(), flag("notifications", true));
    snapshot.insert("speakReplies".into(), flag("speakReplies", false));
    snapshot
}

/// `historyText`: a switch reads on or off.
fn history_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::Bool(on)) => if *on { "on" } else { "off" }.to_owned(),
        Some(Value::String(text)) => text.clone(),
        _ => String::new(),
    }
}

/// `oneLiner`: runs of whitespace as one space, trimmed, at most 200 UTF-16 units.
fn one_liner(value: &str) -> String {
    let line = JsString::from_units(value.encode_utf16().collect())
        .collapse_whitespace()
        .trim();
    line.slice(0, line.len().min(200)).to_string_lossy()
}

/// `rowFor`, then `withRestoreEligibility`: one line of `history.ndjson`.
fn history_row(field: &str, at: i64, actor: &str, via: &str, before: &str, after: &str) -> Obj {
    let (summary, before, after) = if field == "soul" {
        (
            format!("soul: {} → {} bytes", before.len(), after.len()),
            before.to_owned(),
            after.to_owned(),
        )
    } else {
        let (b, a) = (one_liner(before), one_liner(after));
        (
            format!(
                "{field}: {} → {}",
                stringify(&json!(b)),
                stringify(&json!(a))
            ),
            b,
            a,
        )
    };
    let redacted_before = redact_secrets_in_text(&before);
    // Only a soul's exact, unredacted text can be put back.
    let can_restore =
        field == "soul" && before == redacted_before && !has_redaction_marker(&before);
    let mut row = crate::js::obj(json!({
        "id": new_id(),
        "at": at,
        "actor": actor,
        "via": via,
        "field": field,
        "summary": redact_secrets_in_text(&summary),
        "before": redacted_before,
        "after": redact_secrets_in_text(&after),
        "canRestore": can_restore,
    }));
    if field == "soul" && !can_restore {
        row.insert(
            "restoreUnavailableReason".into(),
            json!(
                "This version is missing exact text or contains redacted sensitive text and cannot be restored."
            ),
        );
    }
    row
}

fn with_restore_eligibility(row: &Obj) -> Obj {
    let field = get_str(row, "field").unwrap_or("");
    let raw_before = get_str(row, "before");
    let raw_can_restore = row.get("canRestore").and_then(Value::as_bool);
    let mut redacted = Obj::new();
    for (k, v) in row {
        let next = match v {
            Value::String(s) => Value::String(redact_secrets_in_text(s)),
            other => other.clone(),
        };
        redacted.insert(k.clone(), next);
    }
    let redacted_before = get_str(&redacted, "before");
    let can_restore = field == "soul"
        && raw_before.is_some()
        && raw_can_restore != Some(false)
        && raw_before == redacted_before
        && raw_before.is_some_and(|b| !has_redaction_marker(b));
    redacted.insert("canRestore".into(), Value::Bool(can_restore));
    if field == "soul" && !can_restore {
        redacted.insert(
            "restoreUnavailableReason".into(),
            json!(
                "This version is missing exact text or contains redacted sensitive text and cannot be restored."
            ),
        );
    } else {
        redacted.shift_remove("restoreUnavailableReason");
    }
    redacted
}

/// `/«redacted \d+ chars»/`.
fn has_redaction_marker(text: &str) -> bool {
    text.match_indices("«redacted ").any(|(at, opener)| {
        let rest = &text[at + opener.len()..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        digits > 0 && rest[digits..].starts_with(" chars»")
    })
}

/// `recordProfileChange(botId, "user", "api", before, after)`.
pub fn record_profile_change(data_dir: &Path, bot_id: &str, before: &Obj, after: &Obj) {
    record_profile_change_as(data_dir, bot_id, "user", "api", before, after);
}

/// `recordProfileChange(botId, actor, via, before, after)` (`server/profile-versions.ts:84-101`).
pub fn record_profile_change_as(
    data_dir: &Path,
    bot_id: &str,
    actor: &str,
    via: &str,
    before: &Obj,
    after: &Obj,
) {
    let at = now_ms();
    let rows: Vec<String> = HISTORY_FIELDS
        .iter()
        .filter(|field| before.get(**field) != after.get(**field))
        .map(|field| {
            stringify(&Value::Object(history_row(
                field,
                at,
                actor,
                via,
                &history_text(before.get(*field)),
                &history_text(after.get(*field)),
            )))
        })
        .collect();
    let folder = data_dir.join("bots").join(bot_id);
    if rows.is_empty() || !folder.exists() {
        return;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(folder.join("history.ndjson"))
        .and_then(|mut file| file.write_all(format!("{}\n", rows.join("\n")).as_bytes()));
    if let Err(error) = written {
        eprintln!("[profile-history] could not record a change of {bot_id}: {error}");
    }
}

/// `readHistory(botId, limit)` (`server/profile-versions.ts:118-159`).
pub fn read_history(data_dir: &Path, bot_id: &str, limit: usize) -> Vec<Obj> {
    let path = data_dir.join("bots").join(bot_id).join("history.ndjson");
    let Ok(mut file) = std::fs::File::open(&path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    let size = meta.len();
    let offset = size.saturating_sub(MAX_HISTORY_READ_BYTES);
    if offset > 0 && file.seek(SeekFrom::Start(offset)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::with_capacity((size - offset) as usize);
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let mut end = offset + buf.len() as u64;
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.split('\n').collect();
    let max_rows = limit.clamp(1, 500);
    let min_index = if offset > 0 { 1 } else { 0 };
    let mut rows = Vec::new();
    for index in (min_index..lines.len()).rev() {
        if rows.len() >= max_rows {
            break;
        }
        let line = lines[index];
        let sep = if index + 1 < lines.len() { 1u64 } else { 0 };
        end = end.saturating_sub(line.len() as u64 + sep);
        if line.is_empty() {
            continue;
        }
        let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let is_row = obj.get("at").is_some_and(Value::is_number)
            && obj.get("field").is_some_and(Value::is_string)
            && obj.get("actor").is_some_and(Value::is_string);
        if !is_row {
            continue;
        }
        let has_id = get_str(&obj, "id").is_some_and(|s| !s.is_empty());
        if !has_id {
            let digest: String = Sha256::digest(format!("{end}:{line}").as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            obj.insert("id".into(), json!(format!("legacy-{digest}")));
        }
        rows.push(with_restore_eligibility(&obj));
    }
    rows
}

/// `soulChanges(botId, rows)` (`server/profile-versions.ts:163-174`).
pub fn soul_changes(bot_id: &str, rows: &[Obj]) -> Vec<Value> {
    rows.iter()
        .filter(|row| get_str(row, "field") == Some("soul"))
        .map(|row| {
            let before = get_str(row, "before").unwrap_or("");
            let after = get_str(row, "after").unwrap_or("");
            let diff = unified_diff(before, after, "SOUL.md", DIFF_CAP);
            let raw_actor = get_str(row, "actor").unwrap_or("");
            let actor = match raw_actor {
                "user" | "file" => "person",
                "bot" => "bot",
                "import" | "system" => "import",
                _ => "person",
            };
            let raw_via = get_str(row, "via").unwrap_or("");
            let via = if raw_actor == "file" {
                "disk"
            } else if raw_via == "rollback" || raw_via.starts_with("undo:") {
                "revert"
            } else {
                raw_via
            };
            let can_revert = row.get("canRestore") == Some(&Value::Bool(true));
            let mut out = Obj::new();
            out.insert("id".into(), row.get("id").cloned().unwrap_or(Value::Null));
            out.insert("at".into(), row.get("at").cloned().unwrap_or(Value::Null));
            out.insert("botId".into(), json!(bot_id));
            out.insert("path".into(), json!("SOUL.md"));
            out.insert("actor".into(), json!(actor));
            out.insert("via".into(), json!(via));
            out.insert("kind".into(), json!("edited"));
            out.insert("beforeHash".into(), Value::Null);
            out.insert("afterHash".into(), Value::Null);
            out.insert("diff".into(), json!(diff.text));
            out.insert("added".into(), json!(diff.added));
            out.insert("removed".into(), json!(diff.removed));
            out.insert("canRevert".into(), Value::Bool(can_revert));
            if let Some(reason) = get_str(row, "restoreUnavailableReason")
                && !reason.is_empty()
            {
                out.insert("revertUnavailableReason".into(), json!(reason));
            }
            Value::Object(out)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::obj;

    fn parse(body: Value) -> Result<Value, String> {
        parse_profile_patch(&obj(body)).map(Value::Object)
    }

    #[test]
    fn a_patch_is_read_in_the_schemas_order_and_refused_at_the_first_misfit() {
        assert_eq!(
            parse(json!({ "notifications": false, "name": "Ada", "color": "red" })),
            Ok(json!({ "name": "Ada", "notifications": false }))
        );
        assert_eq!(
            parse(json!({ "mascotFaceColor": null, "mascotBody": "ghost" })),
            Ok(json!({ "mascotBody": "ghost", "mascotFaceColor": null }))
        );
        let refused = [
            (json!({ "name": 5 }), "name must be a string"),
            (
                json!({ "name": "x".repeat(101) }),
                "name must be at most 100 characters",
            ),
            (json!({ "name": "  " }), "name must not be empty"),
            (json!({ "name": "\n" }), "name must not be empty"),
            (json!({ "name": "a\nb" }), "name must fit on one line"),
            (
                json!({ "title": "a\u{2028}b" }),
                "title must fit on one line",
            ),
            (
                json!({ "title": "t".repeat(201) }),
                "title must be at most 200 characters",
            ),
            (
                json!({ "description": "d".repeat(4001) }),
                "description must be at most 4000 characters",
            ),
            (json!({ "soul": 1 }), "soul must be a string"),
            (
                json!({ "soul": "é".repeat(12_001) }),
                "standing instructions must be at most 24000 bytes",
            ),
            (
                json!({ "notifications": "yes" }),
                "notifications must be true or false",
            ),
            (
                json!({ "mascotFaceColor": "red" }),
                "mascotFaceColor must be white, black, or null",
            ),
            // The earlier field of the schema is the one named.
            (
                json!({ "notifications": 1, "title": 2 }),
                "title must be a string",
            ),
        ];
        for (body, error) in refused {
            assert_eq!(parse(body.clone()), Err(error.to_owned()), "{body}");
        }
        assert!(parse(json!({ "title": "", "description": "a\nb" })).is_ok());
        let body = parse(json!({ "mascotBody": "robot" })).expect_err("no such body");
        assert!(body.starts_with("mascotBody must be cursor, blob, "));
        assert!(body.ends_with("katli, or karanji"));
    }

    #[test]
    fn a_change_leaves_a_line_for_each_followed_field() {
        let dir = std::env::temp_dir().join(format!("orb-profile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("bots").join("b1")).expect("the bot's folder");
        let before = profile_snapshot(&obj(
            json!({ "name": "Ada", "title": "", "description": "", "soul": "", "color": "red" }),
        ));
        let after = profile_snapshot(&obj(json!({
            "name": "Ada  \n Lovelace", "title": "", "description": "", "notifications": false,
            "soul": "token=abcdefgh1234 stays out", "color": "blue",
        })));
        record_profile_change(&dir, "b1", &before, &after);
        // A bot without its folder keeps no history, and nothing changed leaves nothing.
        record_profile_change(&dir, "b2", &before, &after);
        record_profile_change(&dir, "b1", &after, &after);
        assert!(!dir.join("bots").join("b2").exists());

        let text = std::fs::read_to_string(dir.join("bots").join("b1").join("history.ndjson"))
            .expect("the history");
        let rows: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("a row"))
            .collect();
        assert_eq!(rows.len(), 3);
        let keys: Vec<&str> = rows[0]
            .as_object()
            .expect("a row")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "id",
                "at",
                "actor",
                "via",
                "field",
                "summary",
                "before",
                "after",
                "canRestore"
            ]
        );
        assert_eq!(rows[0]["field"], json!("name"));
        assert_eq!(rows[0]["summary"], json!(r#"name: "Ada" → "Ada Lovelace""#));
        assert_eq!(rows[0]["after"], json!("Ada Lovelace"));
        assert_eq!(rows[0]["canRestore"], json!(false));
        assert_eq!(rows[1]["field"], json!("soul"));
        assert_eq!(rows[1]["summary"], json!("soul: 0 → 28 bytes"));
        assert_eq!(
            rows[1]["after"],
            json!("token=«redacted 12 chars» stays out")
        );
        // The earlier soul was exact and plain: it can be put back.
        assert_eq!(rows[1]["canRestore"], json!(true));
        assert_eq!(rows[1].get("restoreUnavailableReason"), None);
        assert_eq!(rows[2]["field"], json!("notifications"));
        assert_eq!(rows[2]["summary"], json!(r#"notifications: "on" → "off""#));
        assert!(has_redaction_marker("x «redacted 9 chars» y"));
        assert!(!has_redaction_marker("«redacted chars»"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
