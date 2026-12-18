//! A desktop lending its computer to this server (`server/shared-computers.ts`,
//! `server/routes/shared-computers.ts`, feature F35), as far as a place this port owns takes it.
//!
//! Here lending is on only for the one owner's own sessions (`ownerLends()`: a server only its one
//! owner signs in to, `features.sharedComputers` not `false`). A place with lending switched on for
//! everyone (`features.sharedComputers: true`), moved here (`moved-from.json`) or with a record of
//! lent computers (`lent-computers.json`) stays with the original (`config::Settings::unported`).
//! So no computer is ever lent here: the list is empty, and a poll, lease, result or disconnect
//! finds no computer to answer for.
//!
//! Not ported (the route answers `501`): a registration the original takes
//! (`POST /api/shared-computers/connect` with a valid body, this place's identity and a credential
//! of 64 hex digits), which lends the computer: the jobs, the device link and the record of lent
//! computers.

use serde_json::Value;

/// What `authorize` throws (`403`) for a computer that is not lent by this session.
pub const NOT_AUTHORIZED: &str = "Shared computer is disconnected or not authorized";

/// `LENT_PLATFORMS` (`server/lent-computers.ts:9`).
const LENT_PLATFORMS: [&str; 3] = ["darwin", "win32", "linux"];

/// `z.string().uuid()` of zod 4.6.7: RFC 9562 versions 1 to 8 with the RFC variant, or the nil
/// and max UUIDs, in either case.
pub fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    if text == "00000000-0000-0000-0000-000000000000"
        || text == "ffffffff-ffff-ffff-ffff-ffffffffffff"
    {
        return true;
    }
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
        && (b'1'..=b'8').contains(&bytes[14])
        && matches!(bytes[19], b'8' | b'9' | b'a' | b'b' | b'A' | b'B')
}

fn uuid(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(is_uuid)
}

/// `z.string().min(1).max(120)`.
fn name(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|name| (1..=120).contains(&name.chars().count()))
}

fn boolean(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(_)))
}

fn optional(value: Option<&Value>, valid: impl Fn(&Value) -> bool) -> bool {
    value.is_none_or(valid)
}

/// `folder`: `{ id, name, write }`, strict.
fn folder(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        object
            .keys()
            .all(|key| matches!(key.as_str(), "id" | "name" | "write"))
            && uuid(object.get("id"))
            && name(object.get("name"))
            && boolean(object.get("write"))
    })
}

/// `sharedComputerRegistration.safeParse(body).success` (`server/shared-computers.ts:9-31`).
pub fn registration_valid(body: &Value) -> bool {
    const KEYS: [&str; 15] = [
        "id",
        "name",
        "environmentId",
        "folders",
        "terminal",
        "computer",
        "platform",
        "internet",
        "chrome",
        "commandTimeouts",
        "longCommands",
        "fileEdits",
        "mcpServers",
        "environments",
        "mcpCaller",
    ];
    let Some(object) = body.as_object() else {
        return false;
    };
    let literal_true = |value: &Value| *value == Value::Bool(true);
    object.keys().all(|key| KEYS.contains(&key.as_str()))
        && uuid(object.get("id"))
        && name(object.get("name"))
        && uuid(object.get("environmentId"))
        && object
            .get("folders")
            .and_then(Value::as_array)
            .is_some_and(|folders| folders.len() <= 20 && folders.iter().all(folder))
        && boolean(object.get("terminal"))
        && boolean(object.get("computer"))
        && optional(object.get("platform"), |platform| {
            platform
                .as_str()
                .is_some_and(|platform| LENT_PLATFORMS.contains(&platform))
        })
        && optional(object.get("internet"), |value| value.is_boolean())
        && optional(object.get("chrome"), |value| value.is_boolean())
        && optional(object.get("commandTimeouts"), literal_true)
        && optional(object.get("longCommands"), literal_true)
        && optional(object.get("fileEdits"), literal_true)
        && optional(object.get("mcpServers"), literal_true)
        && optional(object.get("environments"), |environments| {
            environments.as_array().is_some_and(|ids| {
                ids.len() <= 8 && ids.iter().all(|id| id.as_str().is_some_and(is_uuid))
            })
        })
        && optional(object.get("mcpCaller"), literal_true)
}

/// `register`'s credential check: `/^[a-f0-9]{64}$/`.
pub fn secret_valid(secret: &str) -> bool {
    secret.len() == 64
        && secret
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// `/^application\/json\b/i.test(contentType)`.
pub fn json_content_type(content_type: &str) -> bool {
    let bytes = content_type.as_bytes();
    bytes.len() >= 16
        && bytes[..16].eq_ignore_ascii_case(b"application/json")
        && bytes
            .get(16)
            .is_none_or(|next| !(next.is_ascii_alphanumeric() || *next == b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuids_follow_zod() {
        assert!(is_uuid("00000000-0000-4000-8000-000000000099"));
        assert!(is_uuid("FFFFFFFF-FFFF-1FFF-BFFF-FFFFFFFFFFFF"));
        assert!(is_uuid("ffffffff-ffff-ffff-ffff-ffffffffffff"));
        assert!(!is_uuid("FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF"));
        assert!(!is_uuid("00000000-0000-0000-8000-000000000099"));
        assert!(!is_uuid("00000000-0000-4000-c000-000000000099"));
    }

    #[test]
    fn content_types_follow_the_pattern() {
        assert!(json_content_type("application/json"));
        assert!(json_content_type("Application/JSON; charset=utf-8"));
        assert!(json_content_type("application/json-patch"));
        assert!(!json_content_type("application/jsonx"));
        assert!(!json_content_type(" application/json"));
        assert!(!json_content_type(""));
    }
}
