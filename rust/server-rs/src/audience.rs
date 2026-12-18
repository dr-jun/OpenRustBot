//! The audience rule of a Team Cloud (`server/audience.ts`).
//!
//! Everything stored carries an audience: `team` (everyone), `room:<id>` (whoever sees the room)
//! or `member:<person>` (that person only: an Admin is no exception). A turn reads only inputs
//! whose audience includes everyone who will see its answer, and writes only into its own audience.
//! On a My Cloud one person uses everything, so every audience there is the team's.
//!
//! An audience is kept as the original keeps it, a string: the functions here take whatever string
//! they are handed, as the original's do (`layerId` of a string that is no audience names a
//! `member-null` layer, as the original's does).
//!
//! Every function is replayed against answers recorded from the original
//! (`scripts/record-k003.mjs`, `crate::k003_replay`).

use std::collections::HashSet;

use serde_json::Value;

/// `TEAM_AUDIENCE` (`server/audience.ts:7`).
pub const TEAM_AUDIENCE: &str = "team";

/// `[\w-]`: an ASCII letter, digit, `_` or `-`.
fn id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// `/^[\w-]{1,max}$/`.
fn is_id(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && text.chars().all(id_char)
}

/// `roomAudience` (`server/audience.ts:10-12`).
pub fn room_audience(group_id: &str) -> String {
    format!("room:{group_id}")
}

/// `memberAudience` (`server/audience.ts:14-16`).
pub fn member_audience(person: &str) -> String {
    format!("member:{person}")
}

/// `parseAudience` (`server/audience.ts:18-23`): `team`, or `room:`/`member:` and an id of 1 to
/// 200 `[\w-]` characters; anything else (any value that is not a string included) is none.
pub fn parse_audience(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    if text == TEAM_AUDIENCE {
        return Some(text.to_owned());
    }
    let id = text
        .strip_prefix("room:")
        .or_else(|| text.strip_prefix("member:"))?;
    is_id(id, 200).then(|| text.to_owned())
}

/// `audienceRoom` (`server/audience.ts:25-27`).
pub fn audience_room(audience: &str) -> Option<&str> {
    audience.strip_prefix("room:")
}

/// `audienceMember` (`server/audience.ts:29-31`).
pub fn audience_member(audience: &str) -> Option<&str> {
    audience.strip_prefix("member:")
}

/// `mayRead` (`server/audience.ts:35-37`): the team's things reach every turn; a room's only that
/// room's turns; a member's only that member's own.
pub fn may_read(input: &str, turn: &str) -> bool {
    input == TEAM_AUDIENCE || input == turn
}

/// `writesInto` (`server/audience.ts:40-42`): a turn writes into its own audience.
pub fn writes_into(turn: &str) -> &str {
    turn
}

/// `AudienceViewer` (`server/audience.ts:44-49`).
pub struct AudienceViewer<'a> {
    pub admin: bool,
    /// The viewer's person key; none for a session that has none.
    pub person: Option<&'a str>,
    pub sees_room: &'a dyn Fn(&str) -> bool,
}

/// `audienceIncludes` (`server/audience.ts:53-59`): the team's, the rooms the viewer sees (an Admin
/// every room), and their own. A person's private chat is theirs alone.
pub fn audience_includes(audience: &str, viewer: &AudienceViewer<'_>) -> bool {
    if audience == TEAM_AUDIENCE {
        return true;
    }
    if let Some(room) = audience_room(audience) {
        return viewer.admin || (viewer.sees_room)(room);
    }
    match (audience_member(audience), viewer.person) {
        (Some(person), Some(own)) => person == own,
        _ => false,
    }
}

/// `layerId` (`server/audience.ts:63-68`): where a bot's memory for an audience lives.
pub fn layer_id(bot_id: &str, audience: &str) -> String {
    if audience == TEAM_AUDIENCE {
        return bot_id.to_owned();
    }
    if let Some(room) = audience_room(audience) {
        return format!("{bot_id}--room-{room}");
    }
    // `${audienceMember(audience)}` of a string that is no member's audience is "null".
    format!(
        "{bot_id}--member-{}",
        audience_member(audience).unwrap_or("null")
    )
}

/// `/^([\w-]+?)--(room|member)-([\w-]+)$/` (`server/audience.ts:70`): the bot, the kind and the
/// room or person. The first group is lazy: the first `--room-` or `--member-` after at least one
/// character splits, provided something follows it.
fn layer(id: &str) -> Option<(&str, &str, &str)> {
    if !id.chars().all(id_char) {
        return None;
    }
    // All ASCII from here, so byte offsets are character offsets.
    for at in 1..id.len() {
        let rest = &id[at..];
        for kind in ["room", "member"] {
            let Some(after) = rest
                .strip_prefix("--")
                .and_then(|r| r.strip_prefix(kind))
                .and_then(|r| r.strip_prefix('-'))
            else {
                continue;
            };
            if !after.is_empty() {
                return Some((&id[..at], kind, after));
            }
        }
    }
    None
}

/// `isLayerId` (`server/audience.ts:72-74`).
pub fn is_layer_id(id: &str) -> bool {
    layer(id).is_some()
}

/// `baseBotId` (`server/audience.ts:77-80`): the bot a layer belongs to; a bot's own id as it is.
pub fn base_bot_id(id: &str) -> &str {
    layer(id).map_or(id, |(bot, _, _)| bot)
}

/// `layerAudience` (`server/audience.ts:82-86`).
pub fn layer_audience(id: &str) -> String {
    match layer(id) {
        None => TEAM_AUDIENCE.to_owned(),
        Some((_, "room", room)) => room_audience(room),
        Some((_, _, person)) => member_audience(person),
    }
}

/// `threadAudienceFrom` (`server/audience.ts:90-95`): a room's conversation is the room's; a
/// person's conversation with a bot is theirs; the bot's main chat, and a conversation nobody or a
/// marker opened, is the team's.
pub fn thread_audience_from(
    room: Option<&str>,
    starter: Option<&str>,
    markers: &HashSet<String>,
) -> String {
    if let Some(room) = room.filter(|room| !room.is_empty()) {
        return room_audience(room);
    }
    match starter {
        Some(starter) if is_id(starter, 200) && !markers.contains(starter) => {
            member_audience(starter)
        }
        _ => TEAM_AUDIENCE.to_owned(),
    }
}
