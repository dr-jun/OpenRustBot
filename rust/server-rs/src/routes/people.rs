//! The people of a place, their presence, and the team-only routes around them (F10 / K202 and the routes of
//! `SERVER-MAP_v1.0.0.md` §4.4), as a personal self-hosted server answers them:
//!
//! - `GET`, `PUT /api/me` (`server/routes/me.ts`): the name a signed-in person goes by here. Without a session:
//!   `404`, this computer goes by the name in Settings.
//! - `/api/me/welcome` (`me.ts`): a team member's welcome, `404 not found` here.
//! - `/api/me/away-emails` (`server/host/team-away-host.ts`): a Cloud home's, no route here.
//! - `POST /api/presence/active` (`server/routes/presence.ts`, `server/host/brief.ts`): the person opened or used the
//!   app; only the owner's arrival counts ([`crate::brief`]).
//! - `GET /api/team-map` (`server/index.ts`): who hands work to whom. No room is a two-bot conversation on a place
//!   this port holds, so it is what the coordinator has live.
//! - `GET /api/team/people`, `GET /api/team/people/{person}/picture`, `PUT /api/team/reports-to`,
//!   `PUT /api/bots/{id}/reports-to` (`server/routes/team-owners.ts`), `PUT /api/bots/{id}/access`
//!   (`server/routes/bot-access.ts`), `POST /api/bots/{id}/access-request` (`server/host/access-requests.ts`),
//!   `/api/bots/{id}/tasks/{thread}/share` and `/api/bots/{id}/memory/team[/{entry}]`
//!   (`server/routes/conversation-share.ts`): a Team Cloud's. Off a team each answers its refusal before it looks at
//!   the bot or the body, so who may see what is decided only by the gate in front of them (`App::handle`: a member
//!   asking about a bot they may not see is told there is no such bot) and by the session's scope.
//!
//! Each route's pattern takes ids of at most 128 characters (a team memory entry 64, a person's picture
//! `p_` and 22): a longer one, and a method the route does not take, is the original's last answer,
//! `404 no route: METHOD PATH`.
//!
//! Not ported (501, before anything changes):
//! - `PUT /api/me` with a name that is kept: per-person naming (`person-names.json`). Clearing one is ported.
//! - A ping of the owner that says the app's language: `person-languages.json` and the language of the server's lines.
//! - What [`crate::brief`] lists: an arrival that would show the brief while it may be on, and the zones and files the
//!   original and this port may read differently.
//! - `GET /api/team-map` where `runtime.db` holds live work one bot handed another, or cannot be read, or where an older
//!   build's handoff files (`delegations.json`, `delegation-receipts.json`, `room-handoffs.json`) wait to be imported.

use serde_json::{Value, json};

use crate::js::{Obj, now_ms, trim, utf16_len};
use crate::person_names::{DISPLAY_NAME_MAX, clean_display_name, save_cleared};
use crate::turn::App;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::webhooks::no_route;
use super::{Answer, Incoming, json_answer, read_body_limited, refuse};

/// `readBody(req, 8 * 1024)` of `PUT /api/me`.
pub const ME_BODY_LIMIT_BYTES: usize = 8 * 1024;
/// `readBody(req, 4096)` of `POST /api/presence/active`.
pub const PRESENCE_BODY_LIMIT_BYTES: usize = 4096;
/// The longest bot or thread id the team routes' patterns take (`[\w-]{1,128}`).
const ID_MAX: usize = 128;
/// The longest team memory entry id (`[\w-]{1,64}`).
const ENTRY_MAX: usize = 64;

const ME_HERE: &str = "This computer goes by the name in Settings → You and your bots → About you.";
const SEND_NAME: &str = "send { displayName }: the name you go by here, or \"\" to clear it";

const ME: &[Seg] = &[Seg::Lit("me")];
const WELCOME: &[Seg] = &[Seg::Lit("me"), Seg::Lit("welcome")];
const AWAY: &[Seg] = &[Seg::Lit("me"), Seg::Lit("away-emails")];
const PRESENCE: &[Seg] = &[Seg::Lit("presence"), Seg::Lit("active")];
const TEAM_MAP: &[Seg] = &[Seg::Lit("team-map")];
const PEOPLE: &[Seg] = &[Seg::Lit("team"), Seg::Lit("people")];
const PICTURE: &[Seg] = &[
    Seg::Lit("team"),
    Seg::Lit("people"),
    Seg::Id,
    Seg::Lit("picture"),
];
const REPORTS_TO: &[Seg] = &[Seg::Lit("team"), Seg::Lit("reports-to")];
const BOT_ACCESS: &[Seg] = &[Seg::Lit("bots"), Seg::Id, Seg::Lit("access")];
const BOT_ACCESS_REQUEST: &[Seg] = &[Seg::Lit("bots"), Seg::Id, Seg::Lit("access-request")];
const BOT_REPORTS_TO: &[Seg] = &[Seg::Lit("bots"), Seg::Id, Seg::Lit("reports-to")];
const SHARE: &[Seg] = &[
    Seg::Lit("bots"),
    Seg::Id,
    Seg::Lit("tasks"),
    Seg::Id,
    Seg::Lit("share"),
];
const TEAM_MEMORY: &[Seg] = &[
    Seg::Lit("bots"),
    Seg::Id,
    Seg::Lit("memory"),
    Seg::Lit("team"),
];
const TEAM_MEMORY_ENTRY: &[Seg] = &[
    Seg::Lit("bots"),
    Seg::Id,
    Seg::Lit("memory"),
    Seg::Lit("team"),
    Seg::Id,
];

macro_rules! every_method {
    ($($path:literal => $pattern:expr, $handler:expr;)*) => {
        &[$(
            every_method!(@one "GET", $path, $pattern, $handler),
            every_method!(@one "POST", $path, $pattern, $handler),
            every_method!(@one "PUT", $path, $pattern, $handler),
            every_method!(@one "PATCH", $path, $pattern, $handler),
            every_method!(@one "DELETE", $path, $pattern, $handler),
        )*]
    };
    (@one $method:literal, $path:literal, $pattern:expr, $handler:expr) => {
        RouteSpec {
            label: concat!($method, " ", $path),
            method: Some($method),
            pattern: RoutePattern::Exact($pattern),
            paired_allowed: true,
            handler: RouteHandler::Sync($handler),
        }
    };
}

/// Each path with the five methods the original's routes were asked with; what a route does not take is no route.
pub(super) const ROUTES: &[RouteSpec] = every_method! {
    "/api/me" => ME, |app, req, _| app.me(&req);
    "/api/me/welcome" => WELCOME, |_, _, _| refuse(404, "not found");
    "/api/me/away-emails" => AWAY, |_, req, _| no_route(&req);
    "/api/presence/active" => PRESENCE, |app, req, _| app.presence_active(&req);
    "/api/team-map" => TEAM_MAP, |app, req, _| app.team_map(&req);
    "/api/team/people" => PEOPLE, |_, req, _| team_only(&req, "GET");
    "/api/team/people/{person}/picture" => PICTURE, |_, req, p| picture(&req, p[0]);
    "/api/team/reports-to" => REPORTS_TO, |_, req, _| team_only(&req, "PUT");
    "/api/bots/{id}/access" => BOT_ACCESS, |_, req, p| bot_access(&req, p[0]);
    "/api/bots/{id}/access-request" => BOT_ACCESS_REQUEST, |_, req, p| access_request(&req, p[0]);
    "/api/bots/{id}/reports-to" => BOT_REPORTS_TO, |_, req, p| bot_reports_to(&req, p[0]);
    "/api/bots/{id}/tasks/{thread}/share" => SHARE, |_, req, p| team_share(&req, &[(p[0], ID_MAX), (p[1], ID_MAX)]);
    "/api/bots/{id}/memory/team" => TEAM_MEMORY, |_, req, p| team_share(&req, &[(p[0], ID_MAX)]);
    "/api/bots/{id}/memory/team/{entry}" => TEAM_MEMORY_ENTRY, |_, req, p| team_share(&req, &[(p[0], ID_MAX), (p[1], ENTRY_MAX)]);
};

/// `userError("serverError.owner.teamOnly")`.
fn team_only_refusal() -> Answer {
    json_answer(
        400,
        json!({ "error": "Only a team's bots report to someone.", "errorKey": "serverError.owner.teamOnly" }),
    )
}

/// `GET /api/team/people`, `PUT /api/team/reports-to`: a team's people, none here.
fn team_only(request: &Incoming<'_>, method: &str) -> Answer {
    if request.method != method {
        return no_route(request);
    }
    team_only_refusal()
}

/// `GET /api/team/people/{p_…}/picture`: a team member's picture, none here.
fn picture(request: &Incoming<'_>, person: &str) -> Answer {
    if request.method != "GET" || person.len() != 24 || !person.starts_with("p_") {
        return no_route(request);
    }
    refuse(404, "not found")
}

/// `PUT /api/bots/{id}/access`: who a team's bot is shared with, refused before the bot is looked up.
fn bot_access(request: &Incoming<'_>, bot: &str) -> Answer {
    if request.method != "PUT" || bot.len() > ID_MAX {
        return no_route(request);
    }
    refuse(400, "Only a team's bots are shared.")
}

/// `POST /api/bots/{id}/access-request`: asking a team member for a bot, answered as a bot that is not there.
fn access_request(request: &Incoming<'_>, bot: &str) -> Answer {
    if request.method != "POST" || bot.len() > ID_MAX {
        return no_route(request);
    }
    json_answer(
        404,
        json!({ "error": super::NO_SUCH_BOT, "errorKey": "serverError.bot.missing" }),
    )
}

/// `PUT /api/bots/{id}/reports-to`: whom a team's bot reports to.
fn bot_reports_to(request: &Incoming<'_>, bot: &str) -> Answer {
    if request.method != "PUT" || bot.len() > ID_MAX {
        return no_route(request);
    }
    team_only_refusal()
}

/// A conversation shared with the team and a bot's team memory: `404 not found` for any method off a team, where the
/// path's ids fit the pattern.
fn team_share(request: &Incoming<'_>, ids: &[(&str, usize)]) -> Answer {
    if ids.iter().any(|(id, max)| id.len() > *max) {
        return no_route(request);
    }
    refuse(404, "not found")
}

/// `IANA_ZONE`: `^(?:UTC|[A-Za-z][A-Za-z0-9_+-]*(?:\/[A-Za-z0-9_+-]+)+)$`.
fn iana_zone(zone: &str) -> bool {
    if zone == "UTC" {
        return true;
    }
    let part = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'))
    };
    let mut parts = zone.split('/');
    let first = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();
    first
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && part(first)
        && !rest.is_empty()
        && rest.iter().all(|one| part(one))
}

/// `LANGUAGE_TAG`: `/^[a-z]{2,3}(?:-[a-z0-9]{2,8}){0,3}$/i`.
fn language_tag(tag: &str) -> bool {
    let parts: Vec<&str> = tag.split('-').collect();
    let (first, rest) = parts.split_first().expect("split gives one part at least");
    (2..=3).contains(&first.len())
        && first.bytes().all(|b| b.is_ascii_alphabetic())
        && rest.len() <= 3
        && rest.iter().all(|part| {
            (2..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

/// Whether the value names the brief anywhere (`deliver: "brief"`).
fn names_brief(value: &Value) -> bool {
    match value {
        Value::String(text) => text == "brief",
        Value::Array(items) => items.iter().any(names_brief),
        Value::Object(map) => map.values().any(names_brief),
        _ => false,
    }
}

impl App {
    /// `GET`, `PUT /api/me` on a self-hosted server.
    fn me(&self, request: &Incoming<'_>) -> Answer {
        if !request.is_paired_session {
            return refuse(404, ME_HERE);
        }
        match request.method {
            "GET" => {}
            "PUT" => {
                let body = match read_body_limited(request.body_slice(), ME_BODY_LIMIT_BYTES) {
                    Ok(body) => body,
                    Err(answer) => return answer,
                };
                let Some(given) = body
                    .as_object()
                    .and_then(|body| body.get("displayName"))
                    .and_then(Value::as_str)
                else {
                    return refuse(400, SEND_NAME);
                };
                if !trim(given).is_empty() {
                    return match clean_display_name(given) {
                        None => refuse(
                            400,
                            &format!(
                                "Your name is at most {DISPLAY_NAME_MAX} characters, without control characters"
                            ),
                        ),
                        Some(_) => Answer::NotPorted(
                            "a name a person chooses to go by here (person-names.json): per-person naming is not ported"
                                .to_owned(),
                        ),
                    };
                }
                // No one has a chosen name on a place this port holds (`config.rs`): clearing one writes the file
                // with none.
                if let Err(error) = save_cleared(self.data_dir()) {
                    return Answer::NotPorted(format!(
                        "person-names.json could not be written ({error}): the original answers with its own error"
                    ));
                }
            }
            _ => return refuse(405, "method not allowed"),
        }
        let shown_as = request
            .sender
            .as_ref()
            .and_then(|sender| sender.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        json_answer(200, json!({ "displayName": "", "shownAs": shown_as }))
    }

    /// `POST /api/presence/active`.
    fn presence_active(&self, request: &Incoming<'_>) -> Answer {
        if request.method != "POST" {
            return no_route(request);
        }
        let body = match read_body_limited(request.body_slice(), PRESENCE_BODY_LIMIT_BYTES) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let none = Obj::new();
        let given = body.as_object().unwrap_or(&none);
        let zone = given
            .get("timeZone")
            .and_then(Value::as_str)
            .filter(|zone| utf16_len(zone) <= 128 && iana_zone(zone));
        let language = given
            .get("language")
            .and_then(Value::as_str)
            .is_some_and(language_tag);
        // `isOwner(auth)`: a guest's activation is answered, never recorded.
        if !request.is_admin {
            return json_answer(200, json!({ "ok": true, "returned": false }));
        }
        if language {
            return Answer::NotPorted(
                "the language the owner's app shows (person-languages.json): which language the server's lines are written in is not ported"
                    .to_owned(),
            );
        }
        // `validZone(zone)`: a name ICU and this computer's database may read differently is not guessed.
        let zone = match zone {
            None => None,
            Some(name) if crate::brief::known_zone(name).is_some() => Some(name),
            Some(name) => {
                return Answer::NotPorted(format!(
                    "the time zone {name:?}, which this port's time zone database does not read as the original's does"
                ));
            }
        };
        let answer = self
            .brief()
            .active(now_ms() as f64, zone, &self.time_zone, || {
                self.brief_may_be_on()
            });
        match answer {
            Ok(returned) => json_answer(200, json!({ "ok": true, "returned": returned })),
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    /// Why the brief may be on here (`watching()`), or none where it is off.
    fn brief_may_be_on(&self) -> Option<String> {
        if self.connected_apps {
            return Some(
                "the brief, which may be on where connected apps are set up: showing it is not ported".to_owned(),
            );
        }
        match std::fs::read(self.data_dir().join("routines.json")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => Some(
                "routines.json, which could not be read: whether the brief is on is not known here".to_owned(),
            ),
            Ok(bytes) => match crate::js_text::json_parse(&String::from_utf8_lossy(&bytes)) {
                None => Some(
                    "routines.json, which is not JSON: whether the brief is on is not known here".to_owned(),
                ),
                Some(routines) => names_brief(&routines).then(|| {
                    "a routine that delivers to the brief (routines.json): showing the brief is not ported"
                        .to_owned()
                }),
            },
        }
    }

    /// `GET /api/team-map`.
    fn team_map(&self, request: &Incoming<'_>) -> Answer {
        if request.method != "GET" {
            return no_route(request);
        }
        if let Some(reason) = self.handoffs_kept() {
            return Answer::NotPorted(reason);
        }
        json_answer(
            200,
            json!({ "collaborations": [], "queued": [], "running": [] }),
        )
    }

    /// Why the coordinator may hold live work one bot handed another (`coordinator.liveEdges()`), or none.
    fn handoffs_kept(&self) -> Option<String> {
        let dir = self.data_dir();
        for name in [
            "room-handoffs.json",
            "delegations.json",
            "delegation-receipts.json",
        ] {
            if std::fs::symlink_metadata(dir.join(name)).is_ok() {
                return Some(format!(
                    "handoffs an older build kept ({name}), which the original imports into runtime.db: the team map's handoffs are not ported"
                ));
            }
        }
        let db = dir.join("runtime.db");
        if std::fs::symlink_metadata(&db).is_err() {
            return std::fs::symlink_metadata(dir.join("runtime.db-wal"))
                .is_ok()
                .then(|| "a runtime.db-wal without its runtime.db: the team map's handoffs are not ported".to_owned());
        }
        let live = openmausbot_storage::db::MessageDb::open_read_only(&db)
            .ok()
            .and_then(|db| {
                db.connection()
                    .query_row(
                        "SELECT COUNT(*) FROM assignments WHERE parent_id IS NOT NULL AND status NOT IN ('completed', 'failed', 'cancelled')",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .ok()
            });
        match live {
            Some(0) => None,
            Some(_) => Some(
                "work one bot handed another (runtime.db): the team map's handoffs are not ported"
                    .to_owned(),
            ),
            None => Some(
                "runtime.db, which could not be read: the team map's handoffs are not ported"
                    .to_owned(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_and_language_tags_are_matched_as_the_original_matches_them() {
        for zone in [
            "UTC",
            "Asia/Seoul",
            "asia/seoul",
            "Etc/GMT+5",
            "America/Argentina/Buenos_Aires",
            "Not/AZone",
        ] {
            assert!(iana_zone(zone), "{zone}");
        }
        for zone in [
            "",
            "utc",
            "Japan",
            "+05:30",
            "Asia/",
            "/Asia",
            "Asia//Seoul",
            "1Asia/Seoul",
            "Asia/Seoul ",
            "Asia/Seo ul",
            "Asia/Séoul",
        ] {
            assert!(!iana_zone(zone), "{zone}");
        }
        for tag in [
            "en",
            "EN",
            "kor",
            "en-US",
            "zh-hant-tw",
            "en-a1-b2-c3",
            "sr-latn-rs-12345678",
        ] {
            assert!(language_tag(tag), "{tag}");
        }
        for tag in [
            "",
            "e",
            "engl",
            "english",
            "en-",
            "en-u",
            "en-a1-b2-c3-d4",
            "en-123456789",
            "en_US",
            "en US",
            "1n",
        ] {
            assert!(!language_tag(tag), "{tag}");
        }
    }

    #[test]
    fn only_a_routine_that_delivers_to_the_brief_names_it() {
        assert!(!names_brief(
            &json!({ "routines": [{ "deliver": "chat", "name": "Morning brief" }] })
        ));
        assert!(names_brief(
            &json!({ "routines": [{ "deliver": "brief" }] })
        ));
    }
}
