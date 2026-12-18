//! The address of a bot of another place (`server/bot-link/protocol.ts`), as far as the access
//! rules read it: a bot of a person's other place is addressed here as
//! `link-<that place's key>-<its id there>`, and is no record here.
//!
//! Ported: `LINK_PREFIX` and `isLinkedId` (what `server/host/room-access.ts` asks), and what the
//! off link's routes read (`placeSchema`, `LINK_EXPIRES_MS`, see [`crate::bot_link`]). The link's
//! frames and the rest of its schemas and limits are not.

use serde_json::Value;

/// `LINK_PREFIX` (`server/bot-link/protocol.ts:8`).
pub const LINK_PREFIX: &str = "link-";

/// `LINK_EXPIRES_MS` (`server/bot-link/protocol.ts:33`): a link not used for 30 days ends.
pub const LINK_EXPIRES_MS: f64 = 30.0 * 24.0 * 60.0 * 60_000.0;

/// `isLinkedId` (`server/bot-link/protocol.ts:12`): a string that starts with `link-`.
pub fn is_linked_id(bot_id: Option<&str>) -> bool {
    bot_id.is_some_and(|id| id.starts_with(LINK_PREFIX))
}

/// `placeSchema.safeParse(value).success` (`server/bot-link/protocol.ts:47`): exactly
/// `{ id, name }`, an id of 1 to 200 characters and a name of 1 to 120 once trimmed.
pub fn place_valid(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| (1..=200).contains(&id.chars().count()));
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| (1..=120).contains(&crate::js::trim(name).chars().count()));
    id && name && object.keys().all(|key| key == "id" || key == "name")
}
