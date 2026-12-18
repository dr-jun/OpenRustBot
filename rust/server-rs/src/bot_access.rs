//! Who may see, chat with and change a Team Cloud bot (`shared/bot-access.ts`, which is
//! `packages/phone-protocol/src/bot-access.ts`).
//!
//! Four levels, lowest first; a person's level is the highest of what everyone in the team gets
//! and what they were given. Admins and the bot's owner can always edit, so neither is listed.
//!
//! `entryMatches` is [`crate::visibility::entry_matches`]; the visibility a sharing means is
//! [`crate::visibility::BotVisibility`].
//!
//! Replayed against answers recorded from the original (`scripts/record-k003.mjs`).

use serde_json::{Value, json};

use crate::js::{Obj, trim};
use crate::visibility::{BotVisibility, entry_matches};

/// `BotAccessLevel` (`packages/phone-protocol/src/bot-access.ts:5-6`), lowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BotAccessLevel {
    None,
    View,
    Chat,
    Edit,
}

/// `BOT_ACCESS_LEVELS`.
pub const BOT_ACCESS_LEVELS: [BotAccessLevel; 4] = [
    BotAccessLevel::None,
    BotAccessLevel::View,
    BotAccessLevel::Chat,
    BotAccessLevel::Edit,
];

impl BotAccessLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::View => "view",
            Self::Chat => "chat",
            Self::Edit => "edit",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        BOT_ACCESS_LEVELS
            .into_iter()
            .find(|level| level.as_str() == text)
    }

    /// The levels a person can be given (`GRANTED_LEVELS`): every one but `none`.
    pub fn parse_granted(text: &str) -> Option<Self> {
        Self::parse(text).filter(|level| *level != Self::None)
    }

    /// The same level as `auth-rs`'s request checks take it (`memberBotPatchViolation`), which
    /// has no `none`.
    pub fn as_granted(self) -> Option<auth_rs::BotAccessLevel> {
        match self {
            Self::None => None,
            Self::View => Some(auth_rs::BotAccessLevel::View),
            Self::Chat => Some(auth_rs::BotAccessLevel::Chat),
            Self::Edit => Some(auth_rs::BotAccessLevel::Edit),
        }
    }
}

/// `levelRank`: `undefined` ranks as `none`.
pub fn level_rank(level: Option<BotAccessLevel>) -> usize {
    level.unwrap_or(BotAccessLevel::None) as usize
}

/// `atLeast`.
pub fn at_least(level: Option<BotAccessLevel>, wanted: BotAccessLevel) -> bool {
    level_rank(level) >= level_rank(Some(wanted))
}

/// `higherLevel`: `a` unless `b` is higher.
pub fn higher_level(a: BotAccessLevel, b: BotAccessLevel) -> BotAccessLevel {
    if at_least(Some(a), b) { a } else { b }
}

/// `isAccessLevel`.
pub fn is_access_level(value: &Value) -> bool {
    value.as_str().and_then(BotAccessLevel::parse).is_some()
}

/// `BotAccess` (`packages/phone-protocol/src/bot-access.ts:13-16`): what every member may do, and
/// each added person's level by lowercased address, in the order the original's object keeps them
/// (an address is never an integer-like key, so that is the order each was first set).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotAccess {
    pub everyone: BotAccessLevel,
    pub people: Vec<(String, BotAccessLevel)>,
}

impl BotAccess {
    /// `{ everyone: "none", people: {} }`.
    pub fn nobody() -> Self {
        Self {
            everyone: BotAccessLevel::None,
            people: Vec::new(),
        }
    }

    /// `people[entry] = level`: a key already there keeps its place.
    pub fn set(&mut self, entry: &str, level: BotAccessLevel) {
        match self.people.iter_mut().find(|(key, _)| key == entry) {
            Some(slot) => slot.1 = level,
            None => self.people.push((entry.to_owned(), level)),
        }
    }

    /// `delete people[entry]`.
    pub fn remove(&mut self, entry: &str) {
        self.people.retain(|(key, _)| key != entry);
    }

    /// `Object.hasOwn(people, entry)`.
    pub fn has(&self, entry: &str) -> bool {
        self.people.iter().any(|(key, _)| key == entry)
    }

    pub fn level_of(&self, entry: &str) -> Option<BotAccessLevel> {
        self.people
            .iter()
            .find(|(key, _)| key == entry)
            .map(|(_, level)| *level)
    }

    /// The object the original keeps: `{ everyone, people: { address: level } }`.
    pub fn to_value(&self) -> Value {
        let people: Obj = self
            .people
            .iter()
            .map(|(entry, level)| (entry.clone(), json!(level.as_str())))
            .collect();
        json!({ "everyone": self.everyone.as_str(), "people": people })
    }
}

/// A visibility as the original stores it: `"everyone"`, `"admins"` or `{ people: [...] }`.
pub fn visibility_value(visibility: &BotVisibility) -> Value {
    match visibility {
        BotVisibility::Everyone => json!("everyone"),
        BotVisibility::Admins => json!("admins"),
        BotVisibility::People(people) => json!({ "people": people }),
    }
}

/// `accessFromVisibility` (`packages/phone-protocol/src/bot-access.ts:35-39`): a bot nobody set
/// sharing for means what its older visibility meant. `None` is `undefined`.
pub fn access_from_visibility(visibility: Option<&BotVisibility>) -> BotAccess {
    match visibility {
        None | Some(BotVisibility::Everyone) => BotAccess {
            everyone: BotAccessLevel::Chat,
            people: Vec::new(),
        },
        Some(BotVisibility::Admins) => BotAccess::nobody(),
        Some(BotVisibility::People(people)) => {
            let mut access = BotAccess::nobody();
            for entry in people {
                access.set(&trim(entry).to_lowercase(), BotAccessLevel::Chat);
            }
            access
        }
    }
}

/// `visibilityFromAccess` (`packages/phone-protocol/src/bot-access.ts:43-47`): everyone when every
/// member may at least view it, else its owner and the people added, else admins only.
pub fn visibility_from_access(access: &BotAccess, owner: Option<&str>) -> BotVisibility {
    if access.everyone != BotAccessLevel::None {
        return BotVisibility::Everyone;
    }
    let mut people: Vec<String> = Vec::new();
    let owner = owner.filter(|owner| !owner.is_empty());
    for entry in owner
        .into_iter()
        .chain(access.people.iter().map(|(entry, _)| entry.as_str()))
    {
        if !people.iter().any(|seen| seen == entry) {
            people.push(entry.to_owned());
        }
    }
    if people.is_empty() {
        BotVisibility::Admins
    } else {
        BotVisibility::People(people)
    }
}

/// `sharedLevel` (`packages/phone-protocol/src/bot-access.ts:54-60`): what this address may do by
/// the bot's sharing alone, before admins and the owner.
pub fn shared_level(access: &BotAccess, email: &str) -> BotAccessLevel {
    let address = trim(email).to_lowercase();
    let mut level = access.everyone;
    if address.is_empty() {
        return level;
    }
    for (entry, granted) in &access.people {
        if entry_matches(entry, &address) {
            level = higher_level(level, *granted);
        }
    }
    level
}

/// `sameAccess` (`packages/phone-protocol/src/bot-access.ts:62-65`).
pub fn same_access(a: &BotAccess, b: &BotAccess) -> bool {
    a.everyone == b.everyone
        && a.people.len() == b.people.len()
        && a.people
            .iter()
            .all(|(entry, level)| b.level_of(entry) == Some(*level))
}
