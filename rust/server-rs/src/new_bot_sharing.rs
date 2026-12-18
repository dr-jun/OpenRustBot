//! Who a bot is shared with as it is made (`server/new-bot-sharing.ts`).
//!
//! Security invariant: this is on the record before anyone is told the bot exists, so a bot that
//! starts restricted is never shown to someone who may not see it.
//!
//! Each rule answers the fields to spread into the new record, in the original's order: `{}`,
//! `{ visibility }`, `{ access, visibility }` or `{ visibility, access }`. What was asked and what
//! a maker carries are read raw, as stored (`visibility` and `access` are never the `undefined`
//! marker of [`crate::js`]).
//!
//! Replayed against answers recorded from the original (`scripts/record-k003.mjs`).

use serde_json::Value;

use crate::bot_access::{BotAccess, visibility_from_access, visibility_value};
use crate::bot_owners::owner_email;
use crate::js::{Obj, get_str, trim};
use crate::visibility_host::AuthView;

/// JavaScript truthiness of a value as stored: an object is always truthy.
fn present(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    })
}

/// `restricted`: a request that chose anyone but everyone keeps its choice.
fn restricted(asked: Option<&Value>) -> Obj {
    let mut out = Obj::new();
    if let Some(asked) = present(asked)
        && asked.as_str() != Some("everyone")
    {
        out.insert("visibility".into(), asked.clone());
    }
    out
}

/// A rule for a new bot's sharing (`NewBotSharingRule`): `asked` is what the request making the
/// bot chose, if it chose; `owner` is who will look after the bot.
pub type NewBotSharingRule = fn(Option<&Value>, Option<&str>) -> Obj;

/// `sharedUnlessRestricted`: anywhere but a Team Cloud, everyone who can sign in, unless the
/// request restricted it.
pub fn shared_unless_restricted(asked: Option<&Value>, _owner: Option<&str>) -> Obj {
    restricted(asked)
}

/// `privateUntilShared`: on a Team Cloud a bot is its owner's until they share it, as a document
/// is. A request that says who sees it wins, and is kept as it always was.
pub fn private_until_shared(asked: Option<&Value>, owner: Option<&str>) -> Obj {
    if present(asked).is_some() {
        return restricted(asked);
    }
    let access = BotAccess::nobody();
    let visibility = visibility_from_access(&access, owner);
    let mut out = Obj::new();
    out.insert("access".into(), access.to_value());
    out.insert("visibility".into(), visibility_value(&visibility));
    out
}

/// `sharedAsMaker`: a bot another bot makes is shared exactly as its maker is (`maker` carries
/// `visibility` and `access` as stored): bots reach each other only with the same audience.
pub fn shared_as_maker(maker: &Obj) -> Obj {
    let mut out = restricted(maker.get("visibility"));
    if let Some(access) = maker.get("access") {
        out.insert("access".into(), access.clone());
    }
    out
}

/// `newBotOwner`: who looks after a bot a profile is about to become (`reportsTo`, else
/// `createdBy`).
pub fn new_bot_owner(profile: &Obj) -> Option<String> {
    let field = |key: &str| {
        get_str(profile, key)
            .map(trim)
            .filter(|value| !value.is_empty())
    };
    field("reportsTo")
        .or_else(|| field("createdBy"))
        .map(owner_email)
}

/// `teamCreator`: the Team Cloud member behind a request, recorded as the one who made what it
/// makes (`{ createdBy }`, the address as the session has it); nothing anywhere else.
pub fn team_creator(auth: &AuthView<'_>) -> Obj {
    let mut out = Obj::new();
    if !auth.loopback
        && auth.team_member
        && let Some(email) = auth.email.filter(|email| !email.is_empty())
    {
        out.insert("createdBy".into(), Value::String(email.to_owned()));
    }
    out
}
