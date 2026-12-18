//! Reach between bots (`peerAllowed`, `reachRefusal`, `PEER_ACCESS_HELP` of
//! `server/peer-roster.ts`), the part of that file [`crate::roster`] does not hold.
//!
//! Departments are folders, not walls: any bot reaches any other visible bot. Only the bots'
//! audiences narrow it (`sameAudience`), since a teammate others can see would carry this bot's
//! words to people who cannot see it. `canReach` and `peerName` are [`crate::roster`]'s.
//!
//! Replayed against answers recorded from the original (`scripts/record-k003.mjs`).

use crate::js::{Obj, get, truthy};
use crate::roster::{can_reach, peer_name};
use crate::visibility::same_audience;

/// `LookedAfterBy` (`server/peer-roster.ts:131`): the name of the person who looks after a bot,
/// or none when nobody does.
pub type LookedAfterBy<'a> = &'a dyn Fn(&Obj) -> Option<String>;

/// `PEER_ACCESS_HELP` (`server/peer-roster.ts:23`).
pub const PEER_ACCESS_HELP: &str = "Every bot can reach every other bot, in any department, and list_bots shows each one with its exact id. A bot it does not show is archived or shared with different people, so it cannot be reached. Never use computer control to get around this.";

/// `peerAllowed(from, target)` (`server/peer-roster.ts:119-122`) for a target that is a bot: the
/// same audience only. A target given by id alone is always allowed (the original's other form).
pub fn peer_allowed(from: &Obj, target: &Obj) -> bool {
    same_audience(from.get("visibility"), target.get("visibility"))
}

/// `name` of a roster member, as `peerName` reads it.
fn name(bot: &Obj) -> String {
    peer_name(crate::js::get_str(bot, "name").unwrap_or(""))
}

/// `reachRefusal` (`server/peer-roster.ts:134-143`): why `from` cannot reach `target`, in words
/// for the bot; none when it can. `looked_after_by` names the person who looks after a bot.
pub fn reach_refusal(
    from: &Obj,
    target: &Obj,
    looked_after_by: Option<LookedAfterBy<'_>>,
) -> Option<String> {
    if can_reach(from, target) {
        return None;
    }
    if !truthy(get(target, "hidden"))
        && !same_audience(from.get("visibility"), target.get("visibility"))
    {
        let target_name = name(target);
        let who = looked_after_by
            .and_then(|looked_after_by| looked_after_by(target))
            .filter(|who| !who.is_empty());
        let ask = match who {
            Some(who) => format!("ask {}, who looks after it", peer_name(&who)),
            None => "ask an admin".to_owned(),
        };
        return Some(format!(
            "{target_name} is shared with different people from {}, so nothing was sent. Tell the person in one plain sentence: \"{target_name} isn't shared here; {ask}.\" Never use computer control to get around this.",
            name(from)
        ));
    }
    Some(format!(
        "{} cannot be reached from {}. {PEER_ACCESS_HELP}",
        name(target),
        name(from)
    ))
}
