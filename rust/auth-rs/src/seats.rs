//! `seatCount` of `server/routes/seats.ts`: how many people can sign in to this server. A number and
//! nothing about who.

use crate::js;
use crate::record::{PublicSession, Scope};

/// People, not devices: each address on the sign-in list, and each address that holds a session
/// (someone let in by an `@domain` entry counts once they have signed in). Devices paired by code carry
/// no address: they count as one person, the server's owner, unless the owner is known by an address
/// already (an admin on the list, or an admin session with an address). API tokens are not people.
pub fn seat_count(admins: &[String], members: &[String], sessions: &[PublicSession]) -> usize {
    let mut people: Vec<String> = Vec::new();
    let mut add = |address: &str| {
        let person = js::trim(address).to_lowercase();
        if !people.contains(&person) {
            people.push(person);
        }
    };
    for entry in admins.iter().chain(members) {
        if !entry.starts_with('@') {
            add(entry);
        }
    }
    let mut paired = false;
    let mut owner_known = admins.iter().any(|entry| !entry.starts_with('@'));
    for session in sessions {
        if session.token {
            continue;
        }
        match session.email.as_deref().filter(|email| !email.is_empty()) {
            Some(email) => {
                add(email);
                if session.scopes.contains(&Scope::Admin) {
                    owner_known = true;
                }
            }
            None => paired = true,
        }
    }
    people.len() + usize::from(paired && !owner_known)
}
