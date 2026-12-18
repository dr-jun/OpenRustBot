//! Request body field checks (`server/request-auth.ts` and `server/bot-profile.ts`).

use serde_json::{Map, Value};

use crate::js;

/// `BOT_PROFILE_PATCH_FIELDS` (`server/bot-profile.ts`).
pub const BOT_PROFILE_PATCH_FIELDS: &[&str] = &[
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

/// A client may change how a bot looks, never what it may do.
const CLIENT_BOT_PATCH_FIELDS: &[&str] = &[
    "unread",
    "pinned",
    "pinnedMessageId",
    "color",
    "mascotExpression",
    "mascotBody",
    "mascotFaceColor",
    "avatarUrl",
    "avatarCrop",
    "avatarZoom",
    "avatarFocusX",
    "avatarFocusY",
    "sidebarHidden",
    "welcomed",
];

/// How a bot looks to everyone who sees it.
const SHARED_LOOK_FIELDS: &[&str] = &[
    "color",
    "mascotExpression",
    "mascotBody",
    "mascotFaceColor",
    "avatarUrl",
    "avatarCrop",
    "avatarZoom",
    "avatarFocusX",
    "avatarFocusY",
];

/// Extra fields in `BOT_PROFILE_SETTINGS` beyond `CLIENT_BOT_PATCH_FIELDS` and
/// `BOT_PROFILE_PATCH_FIELDS`.
const BOT_PROFILE_EXTRA_SETTINGS: &[&str] = &[
    "hidden",
    "modelSelection",
    "requireAvailableModel",
    "fallback",
    "projects",
    "playbooks",
    "assignedSkills",
];

/// Extra fields in `EDITOR_BOT_PATCH_FIELDS` beyond `BOT_PROFILE_SETTINGS`.
const EDITOR_EXTRA_FIELDS: &[&str] = &[
    "threadId",
    "composio",
    "connectorTools",
    "connectorScopes",
    "mcpServers",
    "toolsOff",
];

/// A member who can only view a bot marks it read, nothing else.
const VIEWER_BOT_PATCH_FIELDS: &[&str] = &["unread"];

/// Same for a room: name and reading state, never its folder or who answers.
const CLIENT_GROUP_PATCH_FIELDS: &[&str] = &[
    "name",
    "bulletin",
    "unread",
    "pinnedMessageId",
    "section",
    "turnTimeoutMinutes",
];

fn is_bot_profile_setting(key: &str) -> bool {
    CLIENT_BOT_PATCH_FIELDS.contains(&key)
        || BOT_PROFILE_PATCH_FIELDS.contains(&key)
        || BOT_PROFILE_EXTRA_SETTINGS.contains(&key)
}

fn is_editor_bot_patch_field(key: &str) -> bool {
    is_bot_profile_setting(key) || EDITOR_EXTRA_FIELDS.contains(&key)
}

/// Access level for [`member_bot_patch_violation`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BotAccessLevel {
    View,
    Chat,
    Edit,
}

impl BotAccessLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Chat => "chat",
            Self::Edit => "edit",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "view" => Some(Self::View),
            "chat" => Some(Self::Chat),
            "edit" => Some(Self::Edit),
            _ => None,
        }
    }
}

/// `clientBotPatchViolation(body, ownMausBot, teamMember)`.
pub fn client_bot_patch_violation(
    body: &Value,
    own_maus_bot: bool,
    team_member: bool,
) -> Option<String> {
    let Some(object) = body.as_object() else {
        return Some("body".to_owned());
    };
    for key in js::object_keys(object) {
        if own_maus_bot && key == "name" {
            continue;
        }
        if !CLIENT_BOT_PATCH_FIELDS.contains(&key)
            || (team_member && !own_maus_bot && SHARED_LOOK_FIELDS.contains(&key))
        {
            return Some(key.to_owned());
        }
    }
    None
}

/// `adminOnlyBotSetting(fields)`: the first field of `fields` beyond a bot's profile; `None` when
/// there is none.
pub fn admin_only_bot_setting(fields: &Map<String, Value>) -> Option<String> {
    js::object_keys(fields)
        .into_iter()
        .find(|key| !is_bot_profile_setting(key))
        .map(str::to_owned)
}

/// `botProfileSettings(fields)`: keeps only keys in `BOT_PROFILE_SETTINGS`, in JavaScript
/// `Object.entries` order.
pub fn bot_profile_settings(fields: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for key in js::object_keys(fields) {
        if is_bot_profile_setting(key)
            && let Some(value) = fields.get(key)
        {
            out.insert(key.to_owned(), value.clone());
        }
    }
    out
}

/// `memberBotPatchViolation(body, level, ownMausBot, teamMember)`.
pub fn member_bot_patch_violation(
    body: &Value,
    level: BotAccessLevel,
    own_maus_bot: bool,
    team_member: bool,
) -> Option<String> {
    if level == BotAccessLevel::Chat {
        return client_bot_patch_violation(body, own_maus_bot, team_member);
    }
    let Some(object) = body.as_object() else {
        return Some("body".to_owned());
    };
    js::object_keys(object)
        .into_iter()
        .find(|key| match level {
            BotAccessLevel::Edit => !is_editor_bot_patch_field(key),
            BotAccessLevel::View => !VIEWER_BOT_PATCH_FIELDS.contains(key),
            BotAccessLevel::Chat => unreachable!(),
        })
        .map(str::to_owned)
}

/// `memberBotCreateViolation(body)`.
pub fn member_bot_create_violation(body: &Map<String, Value>) -> Option<String> {
    let asked_keys: Vec<&str> = js::object_keys(body)
        .into_iter()
        .filter(|&key| key != "settings" && key != "useDefaults")
        .collect();
    let nested_keys: Vec<&str> = match body.get("settings") {
        None => Vec::new(),
        Some(Value::Object(settings)) => js::object_keys(settings),
        Some(_) => vec!["settings"],
    };
    asked_keys
        .into_iter()
        .chain(nested_keys)
        .find(|&key| key == "threadId" || !is_editor_bot_patch_field(key))
        .map(str::to_owned)
}

/// `clientGroupPatchViolation(body)`.
pub fn client_group_patch_violation(body: &Value) -> Option<String> {
    let Some(object) = body.as_object() else {
        return Some("body".to_owned());
    };
    for key in js::object_keys(object) {
        if !CLIENT_GROUP_PATCH_FIELDS.contains(&key) {
            return Some(key.to_owned());
        }
    }
    None
}
