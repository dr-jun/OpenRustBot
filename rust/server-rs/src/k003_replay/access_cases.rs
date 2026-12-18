//! The K003 replay of `shared/bot-access.ts`, the access rules and `VisibleSet` of
//! `server/bot-visibility.ts`, and reach between bots (`server/peer-roster.ts`).

use std::rc::Rc;

use serde_json::{Value, json};

use super::{Tally, cases, fixture, idx, obj, objs, opt, opt_str, or_null, strings};
use crate::bot_access::{
    BotAccess, BotAccessLevel, access_from_visibility, at_least, higher_level, is_access_level,
    level_rank, same_access, shared_level, visibility_from_access, visibility_value,
};
use crate::bot_link_protocol::LINK_PREFIX;
use crate::js::{Obj, trim};
use crate::peer_reach::{PEER_ACCESS_HELP, peer_allowed, reach_refusal};
use crate::team_visibility::{
    PathSubject, ThreadAudiences, Viewer, VisibleSet, access_of, audience_equals, audience_within,
    intersect_audience, member_level, narrowest_audience, not_found_for, parse_bot_access,
    path_subject, room_feeds, routine_run_visible, routine_visible,
};
use crate::visibility::{BotVisibility, parse_visibility, same_audience, stored_visibility};

fn level(text: &Value) -> BotAccessLevel {
    BotAccessLevel::parse(text.as_str().expect("a level")).expect("a level")
}

/// A `BotAccess` as recorded, taken as given (the original's typed value).
fn access(value: &Value) -> BotAccess {
    BotAccess {
        everyone: level(&value["everyone"]),
        people: value["people"]
            .as_object()
            .expect("people")
            .iter()
            .map(|(entry, granted)| (entry.clone(), level(granted)))
            .collect(),
    }
}

/// A `BotVisibility` as recorded, taken as given (not normalised).
fn typed_visibility(value: &Value) -> Option<BotVisibility> {
    match opt(value)? {
        Value::String(text) if text == "everyone" => Some(BotVisibility::Everyone),
        Value::String(text) if text == "admins" => Some(BotVisibility::Admins),
        other => Some(BotVisibility::People(strings(&other["people"]))),
    }
}

pub(super) fn viewer(value: &Value) -> Viewer {
    let email = value
        .get("email")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match value["kind"].as_str() {
        Some("all") => Viewer::All { email },
        _ => Viewer::Member { email },
    }
}

// ---- shared/bot-access.ts and the access rules of server/bot-visibility.ts --------------------

#[test]
fn access_levels_match_the_original() {
    let mut tally = Tally::new("levels");
    for (index, row) in cases("levels").iter().enumerate() {
        let got = match row[0].as_str().unwrap() {
            "higher" => json!(higher_level(level(&row[1]), level(&row[2])).as_str()),
            "atLeast" => json!(at_least(opt(&row[1]).map(level), level(&row[2]))),
            "rank" => json!(level_rank(opt(&row[1]).map(level))),
            "is" => json!(is_access_level(&row[1])),
            other => panic!("unknown level case {other}"),
        };
        tally.check(index, &got, row.as_array().unwrap().last().unwrap());
    }
    tally.finish();

    let mut tally = Tally::new("accessFromVisibility");
    for (index, row) in cases("accessFromVisibility").iter().enumerate() {
        let got = access_from_visibility(typed_visibility(&row[0]).as_ref()).to_value();
        tally.check(index, &got, &row[1]);
    }
    tally.finish();

    let mut tally = Tally::new("visibilityFromAccess");
    for (index, row) in cases("visibilityFromAccess").iter().enumerate() {
        let got = visibility_from_access(&access(&row[0]), row[1].as_str());
        tally.check(index, &visibility_value(&got), &row[2]);
    }
    tally.finish();

    let mut tally = Tally::new("sharedLevel");
    for (index, row) in cases("sharedLevel").iter().enumerate() {
        let got = shared_level(&access(&row[0]), row[1].as_str().unwrap());
        tally.check(index, &json!(got.as_str()), &row[2]);
    }
    tally.finish();

    let mut tally = Tally::new("sameAccess");
    for (index, row) in cases("sameAccess").iter().enumerate() {
        let got = same_access(&access(&row[0]), &access(&row[1]));
        tally.check(index, &json!(got), &row[2]);
    }
    tally.finish();

    let mut tally = Tally::new("parseBotAccess");
    for (index, row) in cases("parseBotAccess").iter().enumerate() {
        let value = match row[1].as_str() {
            Some(text) => serde_json::from_str(text).expect("recorded JSON text"),
            None => row[0].clone(),
        };
        let got = match parse_bot_access(&value) {
            Ok(access) => json!({ "ok": true, "access": access.to_value() }),
            Err(error) => json!({ "ok": false, "error": error }),
        };
        tally.check(index, &got, &row[2]);
    }
    tally.finish();

    let mut tally = Tally::new("accessOf");
    for (index, row) in cases("accessOf").iter().enumerate() {
        tally.check(index, &access_of(&obj(&row[0])).to_value(), &row[1]);
    }
    tally.finish();

    let mut tally = Tally::new("memberLevel");
    for (index, row) in cases("memberLevel").iter().enumerate() {
        let got = member_level(&obj(&row[0]), opt_str(&row[1]));
        tally.check(index, &json!(got.as_str()), &row[2]);
    }
    tally.finish();
}

#[test]
fn audiences_match_the_original() {
    let pool = cases("storedVisibility");
    let mut tally = Tally::new("storedVisibility");
    for (index, row) in pool.iter().enumerate() {
        let stored = visibility_value(&stored_visibility(opt(&row[0])));
        let parsed = match parse_visibility(&row[0]) {
            Ok(visibility) => json!({ "ok": true, "visibility": visibility_value(&visibility) }),
            Err(error) => json!({ "ok": false, "error": error }),
        };
        tally.check(index, &json!([row[0], stored, parsed]), row);
    }
    tally.finish();

    let mut tally = Tally::new("audiencePairs");
    for (index, row) in cases("audiencePairs").iter().enumerate() {
        let a = opt(&pool[idx(&row[0])][0]);
        let b = opt(&pool[idx(&row[1])][0]);
        let got = json!([
            row[0],
            row[1],
            same_audience(a, b),
            audience_within(a, b),
            visibility_value(&intersect_audience(a, b)),
            audience_equals(a, b),
        ]);
        tally.check(index, &got, row);
    }
    tally.finish();

    let lists = cases("narrowestAudience");
    let list = |value: &'static Value| -> Vec<Option<&'static Value>> {
        value.as_array().unwrap().iter().map(opt).collect()
    };
    let mut tally = Tally::new("narrowestAudience");
    for (index, row) in lists.iter().enumerate() {
        let got = visibility_value(&narrowest_audience(&list(&row[0])));
        tally.check(index, &got, &row[1]);
    }
    tally.finish();

    let mut tally = Tally::new("roomFeeds");
    for (index, row) in cases("roomFeeds").iter().enumerate() {
        let members = list(&lists[idx(&row[0])][0]);
        let got = room_feeds(&members, opt(&row[1]));
        tally.check(index, &json!(got), &row[2]);
    }
    tally.finish();
}

// ---- server/peer-roster.ts: reach -------------------------------

#[test]
fn reach_matches_the_original() {
    let bots = objs(&Value::Array(cases("reachBots").to_vec()));
    let looked: Vec<Option<Option<String>>> = cases("reachLookedAfter")
        .iter()
        .map(|who| opt(who).map(|who| who.as_str().map(str::to_owned)))
        .collect();
    let mut tally = Tally::new("reach");
    for (index, row) in cases("reach").iter().enumerate() {
        let from = &bots[idx(&row[0])];
        let target = &bots[idx(&row[1])];
        let refusals: Vec<Value> = looked
            .iter()
            .map(|who| {
                let answer = |_: &Obj| who.clone().flatten();
                let looked_after_by = who
                    .as_ref()
                    .map(|_| &answer as &dyn Fn(&Obj) -> Option<String>);
                or_null(reach_refusal(from, target, looked_after_by))
            })
            .collect();
        // A target given by id alone is always allowed: the original's other form.
        let got = json!([row[0], row[1], peer_allowed(from, target), true, refusals]);
        tally.check(index, &got, row);
    }
    tally.finish();

    let mut tally = Tally::new("peerConstants");
    tally.check(
        0,
        &json!([PEER_ACCESS_HELP, LINK_PREFIX]),
        fixture("peerConstants"),
    );
    tally.finish();
}

// ---- server/bot-visibility.ts: VisibleSet, routines, path subjects ----------------------------

/// A Team Cloud's audiences as the recorder's spec gives them: `of` per conversation, `readers`
/// and routine `homes` when the spec has them.
struct SpecAudiences {
    of: Obj,
    readers: Option<Obj>,
    homes: Option<Obj>,
    person: Option<String>,
}

impl ThreadAudiences for SpecAudiences {
    fn of(&self, thread_id: &str) -> Option<String> {
        self.of
            .get(thread_id)
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    fn person(&self) -> Option<String> {
        self.person.clone()
    }

    fn routine_home(&self, routine: &Obj) -> Option<String> {
        let name = routine.get("name")?.as_str()?;
        self.homes
            .as_ref()?
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    fn readers(&self, thread_id: &str) -> Option<Vec<String>> {
        self.readers
            .as_ref()?
            .get(thread_id)
            .and_then(Value::as_array)
            .map(|readers| {
                readers
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
    }
}

pub(super) fn audiences_from(spec: &Value, viewer: &Viewer) -> Option<Rc<dyn ThreadAudiences>> {
    let spec = spec.as_object()?;
    let person = viewer
        .email()
        .map(|email| trim(email).to_lowercase())
        .filter(|person| !person.is_empty());
    Some(Rc::new(SpecAudiences {
        of: obj(&spec["of"]),
        readers: spec.get("readers").map(obj),
        homes: spec.get("homes").map(obj),
        person,
    }))
}

/// What the recorder's `probe` asks of a set.
pub(super) struct Probes {
    pub(super) bots: Vec<String>,
    pub(super) groups: Vec<String>,
    pub(super) threads: Vec<String>,
    pub(super) sections: Vec<String>,
    pub(super) attachments: Vec<String>,
    pub(super) extra_routines: Vec<Obj>,
    pub(super) extra_runs: Vec<Obj>,
}

pub(super) fn probes() -> Probes {
    let row = fixture("visibleSetWorlds");
    let probes = &row[1];
    Probes {
        bots: strings(&probes["bots"]),
        groups: strings(&probes["groups"]),
        threads: strings(&probes["threads"]),
        sections: strings(&probes["sections"]),
        attachments: strings(&probes["attachments"]),
        extra_routines: objs(&row[2]),
        extra_runs: objs(&row[3]),
    }
}

pub(super) fn referenced(referencing: &Obj, name: &str) -> Vec<String> {
    referencing.get(name).map(strings).unwrap_or_default()
}

pub(super) fn probe(
    visible: &VisibleSet,
    probes: &Probes,
    routines: &[Obj],
    runs: &[Obj],
    referencing: &Obj,
) -> Value {
    let all_routines: Vec<&Obj> = routines.iter().chain(&probes.extra_routines).collect();
    let all_runs: Vec<&Obj> = runs.iter().chain(&probes.extra_runs).collect();
    let mut lookup = |name: &str| referenced(referencing, name);
    json!({
        "everything": visible.everything(),
        "member": visible.member(),
        "filtersThreads": visible.filters_threads(),
        "bot": probes.bots.iter().map(|id| visible.bot(id)).collect::<Vec<_>>(),
        "level": probes.bots.iter().map(|id| visible.level(id).as_str()).collect::<Vec<_>>(),
        "group": probes.groups.iter().map(|id| visible.group(id)).collect::<Vec<_>>(),
        "thread": probes.threads.iter().map(|id| visible.thread(id)).collect::<Vec<_>>(),
        "hides": probes.threads.iter().map(|id| visible.hides(id)).collect::<Vec<_>>(),
        "sections": visible.sections(&probes.sections),
        "routineShown": all_routines.iter().map(|routine| visible.routine_shown(routine)).collect::<Vec<_>>(),
        "routineVisible": all_routines.iter().map(|routine| routine_visible(routine, visible)).collect::<Vec<_>>(),
        "runVisible": all_runs.iter().map(|run| routine_run_visible(run, visible)).collect::<Vec<_>>(),
        "attachment": probes.attachments.iter().map(|name| visible.attachment(name, &mut lookup)).collect::<Vec<_>>(),
    })
}

#[test]
fn visible_sets_match_the_original() {
    let worlds = &fixture("visibleSetWorlds")[0];
    let probes = probes();
    let mut tally = Tally::new("visibleSet");
    for (index, row) in cases("visibleSet").iter().enumerate() {
        let world = &worlds[row[0].as_str().unwrap()];
        let viewer = viewer(&row[1]);
        let audiences = audiences_from(&world["audiences"], &viewer);
        let visible = VisibleSet::new(
            &objs(&world["bots"]),
            &objs(&world["groups"]),
            viewer,
            None,
            audiences,
        );
        let got = probe(
            &visible,
            &probes,
            &objs(&world["routines"]),
            &objs(&world["runs"]),
            &obj(&world["referencing"]),
        );
        tally.check(index, &got, &row[2]);
    }
    tally.finish();

    let mut tally = Tally::new("pathSubject");
    for (index, row) in cases("pathSubject").iter().enumerate() {
        let subject = path_subject(row[0].as_str().unwrap());
        let got = json!([
            row[0],
            or_null(subject.as_ref().map(PathSubject::to_value)),
            or_null(subject.as_ref().map(not_found_for)),
        ]);
        tally.check(index, &got, row);
    }
    tally.finish();
}
