//! Who a Team Cloud bot reports to, kept on its record (`server/bot-owners.ts`): `reportsTo`, and
//! `createdBy`, recorded once; and what a member who left takes with them.
//!
//! The store is reached through [`Owners`] (the original's `Pick<Store, "bots" | "bot" |
//! "patchBot">`), whose `patch_bot` assigns a patch as `Object.assign` does: a key set to
//! [`crate::js::undefined`] stays on the record, as `undefined` stays on the original's, until it
//! is saved. `botOwner` and `chiefConflict` are [`crate::roster`]'s.
//!
//! Replayed against answers recorded from the original (`scripts/record-k003.mjs`).

use serde_json::Value;

use crate::bot_access::{BotAccess, BotAccessLevel, visibility_from_access, visibility_value};
use crate::js::{Obj, get, get_str, trim, truthy, undefined};
use crate::roster::{bot_owner, chief_conflict};
use crate::team_visibility::access_of;

/// `ownerEmail` (`shared/bot-owner.ts:13`).
pub fn owner_email(email: &str) -> String {
    trim(email).to_lowercase()
}

/// What `setReportsTo` and `forgetMember` read and change of the store.
pub trait Owners {
    /// `store.bots`: this place's own bots.
    fn bots(&self) -> Vec<Obj>;
    /// `store.bot(id)`: an own bot, else a stand-in.
    fn bot(&self, id: &str) -> Option<Obj>;
    /// `store.patchBot(id, patch)`: the own bot as it is after the patch; none for any other id.
    fn patch_bot(&mut self, id: &str, patch: &Obj) -> Option<Obj>;
}

/// Why `setReportsTo` refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportsToRefusal {
    /// A bot of `bot_ids` is not here.
    Unavailable,
    /// A Chief of Staff would become the second one its new owner has.
    ChiefConflict,
}

impl ReportsToRefusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::ChiefConflict => "chief-conflict",
        }
    }
}

/// `{ ...bot, [key]: value }`.
fn with(bot: &Obj, key: &str, value: Value) -> Obj {
    let mut next = bot.clone();
    next.insert(key.to_owned(), value);
    next
}

/// `bot.reportsTo === value`, with `None` as `undefined`.
fn reports_to_is(bot: &Obj, value: Option<&str>) -> bool {
    match (get(bot, "reportsTo"), value) {
        (None, None) => true,
        (Some(Value::String(current)), Some(value)) => current == value,
        _ => false,
    }
}

/// `handedOver`: a bot whose sharing was set keeps its visibility with its owner: the new one sees
/// it, and whoever owned it before can still edit it, as with a document handed on. Empty for a
/// bot whose sharing was never set.
fn handed_over(bot: &Obj, next: Option<&str>) -> Obj {
    let mut patch = Obj::new();
    if !bot.contains_key("access") {
        return patch;
    }
    let before = bot_owner(bot);
    let shared = access_of(bot);
    let mut people = shared.clone();
    if let Some(before) = before.as_deref()
        && Some(before) != next
    {
        people.set(before, BotAccessLevel::Edit);
    }
    if let Some(next) = next.filter(|next| !next.is_empty()) {
        people.remove(next);
    }
    let access = BotAccess {
        everyone: shared.everyone,
        people: people.people,
    };
    let visibility = visibility_from_access(&access, next);
    patch.insert("access".into(), access.to_value());
    patch.insert("visibility".into(), visibility_value(&visibility));
    patch
}

/// `setReportsTo` (`server/bot-owners.ts:10-21`): hands each bot to `email`, or with `None` back
/// to whoever created it. Refused when a Chief would become the second one its new owner has.
/// The bots as they are afterwards.
pub fn set_reports_to(
    store: &mut dyn Owners,
    bot_ids: &[&str],
    email: Option<&str>,
) -> Result<Vec<Obj>, ReportsToRefusal> {
    let mut ids: Vec<&str> = Vec::new();
    for id in bot_ids {
        if !ids.contains(id) {
            ids.push(id);
        }
    }
    if !ids.iter().all(|id| store.bot(id).is_some()) {
        return Err(ReportsToRefusal::Unavailable);
    }
    let reports_to = email.map(owner_email);
    let reports_to_value = || {
        reports_to
            .as_ref()
            .map_or_else(undefined, |email| Value::String(email.clone()))
    };
    let next_bots: Vec<Obj> = store
        .bots()
        .into_iter()
        .map(|bot| {
            if get_str(&bot, "id").is_some_and(|id| ids.contains(&id)) {
                with(&bot, "reportsTo", reports_to_value())
            } else {
                bot
            }
        })
        .collect();
    if chief_conflict(&next_bots) {
        return Err(ReportsToRefusal::ChiefConflict);
    }
    for id in &ids {
        let Some(bot) = store.bot(id) else { continue };
        if reports_to_is(&bot, reports_to.as_deref()) {
            continue;
        }
        let next_owner = bot_owner(&with(&bot, "reportsTo", reports_to_value()));
        let mut patch = Obj::new();
        patch.insert("reportsTo".into(), reports_to_value());
        for (key, value) in handed_over(&bot, next_owner.as_deref()) {
            patch.insert(key, value);
        }
        store.patch_bot(id, &patch);
    }
    Ok(ids.iter().filter_map(|id| store.bot(id)).collect())
}

/// `setCreatedBy` (`server/bot-owners.ts:34-37`): recorded once.
pub fn set_created_by(store: &mut dyn Owners, bot_id: &str, email: &str) {
    if let Some(bot) = store.bot(bot_id)
        && !truthy(get(&bot, "createdBy"))
    {
        let mut patch = Obj::new();
        patch.insert("createdBy".into(), Value::String(owner_email(email)));
        store.patch_bot(bot_id, &patch);
    }
}

/// `forgetMember` (`server/bot-owners.ts:43-70`): a member who left a Team Cloud. No bot is shared
/// with them by name or looked after by them any more, so joining again restores nothing. A bot
/// they looked after is nobody's (its asks go to the Admins); a Chief that would then be a second
/// one in its department gives up its crown. `share` writes a bot's sharing (and its visibility
/// with it). Answers the bots they looked after.
pub fn forget_member(
    store: &mut dyn Owners,
    email: &str,
    share: &mut dyn FnMut(&Obj, &BotAccess),
) -> Vec<Obj> {
    let address = owner_email(email);
    let mut handed_back = Vec::new();
    let count = store.bots().len();
    for index in 0..count {
        let Some(bot) = store.bots().into_iter().nth(index) else {
            break;
        };
        let own_person = get(&bot, "defaultBot")
            .and_then(Value::as_object)
            .is_some_and(|mark| truthy(get(mark, "person")));
        if own_person {
            continue;
        }
        let looked = bot_owner(&bot).as_deref() == Some(address.as_str());
        let reports = get_str(&bot, "reportsTo") == Some(address.as_str());
        let created = get_str(&bot, "createdBy") == Some(address.as_str());
        let named = reports || created;
        let shared = access_of(&bot);
        let added = shared.has(&address);
        if !looked && !named && !added {
            continue;
        }
        let mut current = bot.clone();
        if looked || named {
            let mut patch = Obj::new();
            if looked || reports {
                patch.insert("reportsTo".into(), undefined());
            }
            if looked || created {
                patch.insert("createdBy".into(), undefined());
            }
            let bot_id = get_str(&bot, "id").unwrap_or("").to_owned();
            if truthy(get(&bot, "chiefOfStaff")) {
                let next_bots: Vec<Obj> = store
                    .bots()
                    .into_iter()
                    .map(|other| {
                        if get_str(&other, "id") == Some(bot_id.as_str()) {
                            let mut next = other;
                            for (key, value) in &patch {
                                next.insert(key.clone(), value.clone());
                            }
                            next
                        } else {
                            other
                        }
                    })
                    .collect();
                if chief_conflict(&next_bots) {
                    patch.insert("chiefOfStaff".into(), Value::Bool(false));
                }
            }
            current = store.patch_bot(&bot_id, &patch).unwrap_or(current);
            if looked {
                handed_back.push(current.clone());
            }
        }
        let sharing_set = bot.contains_key("access");
        let visibility_object = matches!(
            bot.get("visibility"),
            Some(Value::Object(_) | Value::Array(_) | Value::Null)
        );
        if added || (looked && sharing_set) || (looked && visibility_object) {
            let mut people = shared.clone();
            people.remove(&address);
            share(
                &current,
                &BotAccess {
                    everyone: shared.everyone,
                    people: people.people,
                },
            );
        }
    }
    handed_back
}
