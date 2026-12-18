//! The K003 replay of `server/new-bot-sharing.ts`, `server/bot-owners.ts`,
//! `server/host/room-access.ts` and `server/host/visibility-host.ts`.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{Value, json};

use super::access_cases::{audiences_from, probe, probes, referenced, viewer};
use super::{Tally, cases, fixture, idx, obj, objs, opt, opt_str, or_null, recorded, strings};
use crate::bot_access::BotAccess;
use crate::bot_owners::{Owners, forget_member, owner_email, set_created_by, set_reports_to};
use crate::js::{Obj, get_str, undefined};
use crate::new_bot_sharing::{
    new_bot_owner, private_until_shared, shared_as_maker, shared_unless_restricted, team_creator,
};
use crate::room_access::{PRIVATE_CHAT_ROOM_WRITE, PersonalReach, RoomAccess, RoomStore};
use crate::team_visibility::{PathSubject, ThreadAudiences, Viewer};
use crate::visibility_host::{AuthView, VisibilityDeps, VisibilityHost, viewer_for};

fn id_of(record: &Obj) -> &str {
    get_str(record, "id").unwrap_or("")
}

fn or_undefined(value: Option<String>) -> Value {
    value.map_or_else(undefined, Value::String)
}

fn auth_view(auth: &Value) -> AuthView<'_> {
    AuthView {
        loopback: auth["kind"] == "loopback",
        admin: auth["scopes"]
            .as_array()
            .is_some_and(|scopes| scopes.iter().any(|scope| scope == "admin")),
        email: auth["session"]["email"].as_str(),
        team_member: auth["session"]["membershipAuthority"] == "team",
    }
}

// ---- server/new-bot-sharing.ts ----------------------------------------------------------------

#[test]
fn new_bot_sharing_matches_the_original() {
    let mut tally = Tally::new("newBotSharing");
    for (index, row) in cases("newBotSharing").iter().enumerate() {
        let asked = opt(&row[0]);
        let owner = row[1].as_str();
        let got = json!([
            row[0],
            row[1],
            shared_unless_restricted(asked, owner),
            private_until_shared(asked, owner),
        ]);
        tally.check(index, &got, row);
    }
    tally.finish();

    let mut tally = Tally::new("sharedAsMaker");
    for (index, row) in cases("sharedAsMaker").iter().enumerate() {
        tally.check(
            index,
            &Value::Object(shared_as_maker(&obj(&row[0]))),
            &row[1],
        );
    }
    tally.finish();

    let mut tally = Tally::new("newBotOwner");
    for (index, row) in cases("newBotOwner").iter().enumerate() {
        tally.check(index, &or_null(new_bot_owner(&obj(&row[0]))), &row[1]);
    }
    tally.finish();

    let mut tally = Tally::new("viewerFor");
    for (index, row) in cases("viewerFor").iter().enumerate() {
        let auth = auth_view(&row[0]);
        let got = json!([
            row[0],
            row[1],
            viewer_for(&auth, row[1].as_bool().unwrap()).to_value(),
            team_creator(&auth),
        ]);
        tally.check(index, &got, row);
    }
    tally.finish();
}

// ---- server/bot-owners.ts ---------------------------------------------------------------------

/// The recorder's store: own bots and stand-ins; `patchBot` records the patch and assigns it to
/// an own bot as `Object.assign` does.
struct OwnersFake {
    bots: Vec<Obj>,
    stand_ins: Vec<Obj>,
    events: Rc<RefCell<Vec<Value>>>,
}

impl OwnersFake {
    fn new(world: &Value) -> Self {
        Self {
            bots: objs(&world["bots"]),
            stand_ins: objs(&world["standIns"]),
            events: Rc::new(RefCell::new(Vec::new())),
        }
    }
}

impl Owners for OwnersFake {
    fn bots(&self) -> Vec<Obj> {
        self.bots.clone()
    }

    fn bot(&self, id: &str) -> Option<Obj> {
        self.bots
            .iter()
            .chain(&self.stand_ins)
            .find(|bot| id_of(bot) == id)
            .cloned()
    }

    fn patch_bot(&mut self, id: &str, patch: &Obj) -> Option<Obj> {
        self.events
            .borrow_mut()
            .push(json!(["patch", id, Value::Object(patch.clone())]));
        let bot = self.bots.iter_mut().find(|bot| id_of(bot) == id)?;
        crate::js::assign(bot, patch);
        Some(bot.clone())
    }
}

fn bots_value(bots: &[Obj]) -> Value {
    Value::Array(bots.iter().cloned().map(Value::Object).collect())
}

#[test]
fn bot_owners_match_the_original() {
    let world = &fixture("ownersWorld")[0];

    let mut tally = Tally::new("setReportsTo");
    for (index, row) in cases("setReportsTo").iter().enumerate() {
        let mut store = OwnersFake::new(world);
        let ids: Vec<String> = strings(&row[0]);
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let answer = match set_reports_to(&mut store, &ids, row[1].as_str()) {
            Ok(bots) => json!({ "ok": true, "bots": bots_value(&bots) }),
            Err(reason) => json!({ "ok": false, "reason": reason.as_str() }),
        };
        let events = Value::Array(store.events.take());
        let got = json!([row[0], row[1], answer, events, bots_value(&store.bots)]);
        tally.check(index, &got, row);
    }
    tally.finish();

    let mut tally = Tally::new("setCreatedBy");
    for (index, row) in cases("setCreatedBy").iter().enumerate() {
        let mut store = OwnersFake::new(world);
        set_created_by(
            &mut store,
            row[0].as_str().unwrap(),
            row[1].as_str().unwrap(),
        );
        let events = Value::Array(store.events.take());
        let got = json!([row[0], row[1], events, bots_value(&store.bots)]);
        tally.check(index, &got, row);
    }
    tally.finish();

    let mut tally = Tally::new("forgetMember");
    for (index, row) in cases("forgetMember").iter().enumerate() {
        let mut store = OwnersFake::new(world);
        let events = Rc::clone(&store.events);
        let mut share = |bot: &Obj, access: &BotAccess| {
            events.borrow_mut().push(json!([
                "share",
                Value::Object(bot.clone()),
                access.to_value()
            ]));
        };
        let answer = forget_member(&mut store, row[0].as_str().unwrap(), &mut share);
        let events = Value::Array(store.events.take());
        let got = json!([row[0], bots_value(&answer), events, bots_value(&store.bots)]);
        tally.check(index, &got, row);
    }
    tally.finish();

    let mut tally = Tally::new("ownerEmail");
    for (index, row) in cases("ownerEmail").iter().enumerate() {
        tally.check(
            index,
            &json!(owner_email(row[0].as_str().unwrap())),
            &row[1],
        );
    }
    tally.finish();
}

// ---- server/host/room-access.ts ---------------------------------------------------------------

/// The recorder's store for room access.
struct RoomWorld {
    bots: Vec<Obj>,
    stand_ins: Vec<Obj>,
    groups: Vec<Obj>,
    messages: Obj,
}

fn tasks(record: &Obj) -> impl Iterator<Item = &Obj> {
    record
        .get("tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

fn holds_thread(record: &Obj, thread_id: &str) -> bool {
    get_str(record, "threadId") == Some(thread_id)
        || tasks(record).any(|task| get_str(task, "threadId") == Some(thread_id))
}

impl RoomStore for RoomWorld {
    fn bot(&self, id: &str) -> Option<&Obj> {
        self.bots
            .iter()
            .find(|bot| id_of(bot) == id)
            .or_else(|| self.stand_ins.iter().find(|bot| id_of(bot) == id))
    }

    fn group(&self, id: &str) -> Option<&Obj> {
        self.groups.iter().find(|group| id_of(group) == id)
    }

    fn group_by_thread(&self, thread_id: &str) -> Option<&Obj> {
        self.groups
            .iter()
            .find(|group| holds_thread(group, thread_id))
    }

    fn group_task_by_thread(&self, group_id: &str, thread_id: &str) -> Option<&Obj> {
        let group = self.group(group_id)?;
        if crate::js::truthy(crate::js::get(group, "dm")) {
            return None;
        }
        tasks(group).find(|task| get_str(task, "threadId") == Some(thread_id))
    }

    fn task_by_thread(&self, bot_id: &str, thread_id: &str) -> Option<&Obj> {
        let bot = self.bots.iter().find(|bot| id_of(bot) == bot_id)?;
        tasks(bot).find(|task| get_str(task, "threadId") == Some(thread_id))
    }

    fn message_count(&self, thread_id: &str) -> usize {
        self.messages
            .get(thread_id)
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize
    }
}

/// The recorder's person's own reach: `carries` names `from>target` pairs; `refusals` answers
/// per pair (a string, or null for none).
struct ReachFake {
    carries: Vec<String>,
    refusals: Obj,
}

impl PersonalReach for ReachFake {
    fn carries(&self, from: &Obj, target: &Obj, _from_thread_id: &str, _node: &Obj) -> bool {
        let pair = format!("{}>{}", id_of(from), id_of(target));
        self.carries.contains(&pair)
    }

    fn refusal(&self, from: &Obj, target: &Obj, _thread_id: &str) -> Option<String> {
        let pair = format!("{}>{}", id_of(from), id_of(target));
        self.refusals
            .get(&pair)
            .and_then(Value::as_str)
            .map(str::to_owned)
    }
}

#[test]
fn room_access_matches_the_original() {
    let recorded_world = fixture("roomAccessWorld");
    let (world, looked, reach_specs, setups, nodes, parents) = (
        &recorded_world[0],
        &recorded_world[1],
        &recorded_world[2],
        &recorded_world[3],
        objs(&recorded_world[4]),
        &recorded_world[5],
    );
    let store = RoomWorld {
        bots: objs(&world["bots"]),
        stand_ins: objs(&world["standIns"]),
        groups: objs(&world["groups"]),
        messages: obj(&world["messages"]),
    };
    let private = obj(&world["private"]);
    let private_to = |thread_id: &str| {
        private
            .get(thread_id)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let looked = obj(looked);
    let looked_after_by = |bot: &Obj| {
        looked
            .get(id_of(bot))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let parent = |index: &Value| opt(&parents[idx(index)]).map(obj);
    let reaches: Vec<Option<ReachFake>> = reach_specs
        .as_array()
        .unwrap()
        .iter()
        .map(|spec| {
            spec.as_object().map(|spec| ReachFake {
                carries: strings(&spec["carries"]),
                refusals: obj(&spec["refusals"]),
            })
        })
        .collect();
    let accesses: Vec<RoomAccess<'_, RoomWorld>> = setups
        .as_array()
        .unwrap()
        .iter()
        .map(|setup| RoomAccess {
            store: &store,
            private_to: &private_to,
            looked_after_by: (setup["looked"] == true)
                .then_some(&looked_after_by as &dyn Fn(&Obj) -> Option<String>),
            personal_reach: setup["reach"].as_u64().map(|index| {
                reaches[index as usize].as_ref().expect("a reach") as &dyn PersonalReach
            }),
        })
        .collect();

    let answers = cases("roomHandoffProblemAnswers");
    let mut tally = Tally::new("roomHandoffProblem");
    for (index, row) in cases("roomHandoffProblem").iter().enumerate() {
        let access = &accesses[idx(&row[0])];
        let got = access.room_handoff_problem(&nodes[idx(&row[1])], parent(&row[2]).as_ref());
        tally.check(index, &or_undefined(got), &answers[idx(&row[3])]);
    }
    tally.finish();

    let plain = RoomAccess {
        store: &store,
        private_to: &private_to,
        looked_after_by: None,
        personal_reach: None,
    };
    let answers = cases("roomHandoffTargetAnswers");
    let mut tally = Tally::new("roomHandoffTarget");
    for (index, row) in cases("roomHandoffTarget").iter().enumerate() {
        let got = plain.room_handoff_target(&nodes[idx(&row[0])], parent(&row[1]).as_ref());
        tally.check(index, &Value::Object(got), &answers[idx(&row[2])]);
    }
    tally.finish();

    let mut tally = Tally::new("roomRootProblem");
    for (index, row) in cases("roomRootProblem").iter().enumerate() {
        let got = plain
            .room_root_problem(&nodes[idx(&row[0])])
            .map(str::to_owned);
        tally.check(index, &or_undefined(got), &row[1]);
    }
    tally.finish();

    let mut tally = Tally::new("laneRoomThread");
    for (index, row) in cases("laneRoomThread").iter().enumerate() {
        let got = plain.lane_room_thread(&nodes[idx(&row[0])]);
        tally.check(index, &or_undefined(got), &row[1]);
    }
    tally.finish();

    let groups = objs(fixture("roomTalksGroups"));
    let mut tally = Tally::new("roomTalks");
    for (index, row) in cases("roomTalks").iter().enumerate() {
        let group = &groups[idx(&row[0])];
        let verdict = match plain.room_talks(row[1].as_str().unwrap(), group, opt_str(&row[2])) {
            Ok(()) => json!({ "ok": true }),
            Err(problem) => json!({ "ok": false, "problem": problem.as_str() }),
        };
        tally.check(index, &verdict, &row[3]);
    }
    tally.finish();

    let mut tally = Tally::new("roomSetupPending");
    for (index, row) in cases("roomSetupPending").iter().enumerate() {
        let group = &groups[idx(&row[0])];
        tally.check(index, &json!(plain.room_setup_pending(group)), &row[1]);
    }
    tally.finish();

    let mut tally = Tally::new("roomConstants");
    tally.check(
        0,
        &json!([PRIVATE_CHAT_ROOM_WRITE]),
        fixture("roomConstants"),
    );
    tally.finish();
}

// ---- server/host/visibility-host.ts -----------------------------------------------------------

/// The store, routines and files a host scenario runs on, changed between its steps.
struct HostState {
    bots: Vec<Obj>,
    stand_ins: Vec<Obj>,
    groups: Vec<Obj>,
    routines: Option<Vec<Obj>>,
    runs: Vec<Obj>,
    referencing: Obj,
    audiences: Value,
    patches: Vec<Value>,
    calls: u64,
    now: i64,
}

struct HostFake {
    state: RefCell<HostState>,
    team: bool,
}

impl VisibilityDeps for HostFake {
    fn bots(&self) -> Vec<Obj> {
        self.state.borrow().bots.clone()
    }

    fn groups(&self) -> Vec<Obj> {
        self.state.borrow().groups.clone()
    }

    fn bot(&self, id: &str) -> Option<Obj> {
        let state = self.state.borrow();
        state
            .bots
            .iter()
            .chain(&state.stand_ins)
            .find(|bot| id_of(bot) == id)
            .cloned()
    }

    fn group(&self, id: &str) -> Option<Obj> {
        let state = self.state.borrow();
        state
            .groups
            .iter()
            .find(|group| id_of(group) == id)
            .cloned()
    }

    fn bot_by_thread(&self, thread_id: &str) -> Option<Obj> {
        let state = self.state.borrow();
        state
            .bots
            .iter()
            .find(|bot| holds_thread(bot, thread_id))
            .cloned()
    }

    fn group_by_thread(&self, thread_id: &str) -> Option<Obj> {
        let state = self.state.borrow();
        state
            .groups
            .iter()
            .find(|group| holds_thread(group, thread_id))
            .cloned()
    }

    /// `patchGroup(id, { audienceFloor })`, recorded; a floor of none leaves the key out, as the
    /// store saves `undefined`.
    fn patch_group_floor(&self, group_id: &str, audience_floor: Option<Value>) {
        let mut state = self.state.borrow_mut();
        let recorded = audience_floor.clone().unwrap_or_else(undefined);
        state
            .patches
            .push(json!([group_id, { "audienceFloor": recorded }]));
        for group in &mut state.groups {
            if id_of(group) == group_id {
                match &audience_floor {
                    Some(floor) => {
                        group.insert("audienceFloor".into(), floor.clone());
                    }
                    None => {
                        group.shift_remove("audienceFloor");
                    }
                }
            }
        }
    }

    fn list_routines(&self) -> Option<Vec<Obj>> {
        self.state.borrow().routines.clone()
    }

    fn list_runs(&self) -> Option<Vec<Obj>> {
        let state = self.state.borrow();
        state.routines.as_ref().map(|_| state.runs.clone())
    }

    fn audiences_for(&self, viewer: &Viewer) -> Option<Rc<dyn ThreadAudiences>> {
        if !self.team {
            return None;
        }
        audiences_from(&self.state.borrow().audiences, viewer)
    }

    fn threads_referencing(&self, name: &str) -> Vec<String> {
        let mut state = self.state.borrow_mut();
        state.calls += 1;
        referenced(&state.referencing, name)
    }

    fn now(&self) -> i64 {
        self.state.borrow().now
    }
}

/// The numbers a `fill…` step names its entries with.
fn fill_range(op: &Value) -> std::ops::Range<u64> {
    let from = op["from"].as_u64().expect("from");
    from..from + op["n"].as_u64().expect("n")
}

#[test]
fn visibility_host_matches_the_original() {
    let now = recorded()["meta"]["now"]
        .as_i64()
        .expect("the recorded clock");
    let probes = probes();
    let pools = fixture("visibilityHostPools");
    let subjects: Vec<PathSubject> = pools[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|subject| PathSubject::from_value(subject).expect("a subject"))
        .collect();
    let bodies = pools[1].as_array().unwrap();
    let mut total = 0;
    for scenario in cases("visibilityHost") {
        let name = scenario[0].as_str().unwrap();
        let world = &scenario[1];
        let team = scenario[2].as_bool().unwrap();
        let fake = Rc::new(HostFake {
            state: RefCell::new(HostState {
                bots: objs(&world["bots"]),
                stand_ins: objs(&world["standIns"]),
                groups: objs(&world["groups"]),
                routines: world["routines"]
                    .as_array()
                    .map(|_| objs(&world["routines"])),
                runs: objs(&world["runs"]),
                referencing: obj(&world["referencing"]),
                audiences: world["audiences"].clone(),
                patches: Vec::new(),
                calls: 0,
                now,
            }),
            team,
        });
        let deps: Rc<dyn VisibilityDeps> = fake.clone();
        let host = VisibilityHost::new(Rc::clone(&deps), team);
        let mut tally = Tally::new("visibilityHost");
        let ops = scenario[3].as_array().unwrap();
        let results = scenario[4].as_array().unwrap();
        for (index, (op, want)) in ops.iter().zip(results).enumerate() {
            let got = match op["op"].as_str().unwrap() {
                "viewerFor" => host.viewer_for(&auth_view(&op["auth"])).to_value(),
                "threadOwner" => Value::Array(
                    op["ids"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|id| {
                            host.thread_owner(id.as_str().unwrap())
                                .as_ref()
                                .map_or_else(
                                    undefined,
                                    crate::team_visibility::ThreadOwner::to_value,
                                )
                        })
                        .collect(),
                ),
                "probe" => {
                    let visible = host.visible_to(&viewer(&op["viewer"]));
                    let (routines, runs, referencing) = {
                        let state = fake.state.borrow();
                        (
                            state.routines.clone().unwrap_or_default(),
                            state.runs.clone(),
                            state.referencing.clone(),
                        )
                    };
                    probe(&visible, &probes, &routines, &runs, &referencing)
                }
                "threadShown" => {
                    let shown = host.thread_shown(&auth_view(&op["auth"]));
                    json!(
                        probes
                            .threads
                            .iter()
                            .map(|id| shown(id))
                            .collect::<Vec<_>>()
                    )
                }
                "subject" => {
                    let visible = host.visible_to(&viewer(&op["viewer"]));
                    let mut out: Vec<Value> = subjects
                        .iter()
                        .map(|subject| json!(host.subject_visible(subject, &visible)))
                        .collect();
                    out.push(json!(fake.state.borrow().calls));
                    Value::Array(out)
                }
                "subjectOne" => {
                    let visible = host.visible_to(&viewer(&op["viewer"]));
                    let subject = PathSubject::from_value(&op["subject"]).expect("a subject");
                    let shown = host.subject_visible(&subject, &visible);
                    json!([shown, fake.state.borrow().calls])
                }
                "hiddenRoutineTarget" => {
                    let visible = host.visible_to(&viewer(&op["viewer"]));
                    json!(
                        bodies
                            .iter()
                            .map(|body| host.hidden_routine_target(body, &visible))
                            .collect::<Vec<_>>()
                    )
                }
                "rooms" => {
                    let (groups, bots) = {
                        let state = fake.state.borrow();
                        (state.groups.clone(), state.bots.clone())
                    };
                    Value::Array(
                        groups
                            .iter()
                            .map(|group| {
                                let audiences: Vec<Value> = host
                                    .room_member_audiences(group)
                                    .into_iter()
                                    .map(|audience| audience.unwrap_or_else(undefined))
                                    .collect();
                                let feeds: Vec<bool> = bots
                                    .iter()
                                    .map(|bot| host.room_feeds_bot(group, bot))
                                    .collect();
                                json!([audiences, feeds])
                            })
                            .collect(),
                    )
                }
                "readable" => {
                    let can_read = strings(&op["canRead"]);
                    Value::Array(
                        strings(&op["threads"])
                            .iter()
                            .map(|thread| {
                                let can_read = can_read.clone();
                                let readable = VisibilityHost::new(Rc::clone(&deps), team)
                                    .readable_by_thread_audience(thread, move |other| {
                                        can_read.iter().any(|id| id == other)
                                    });
                                json!(
                                    probes
                                        .threads
                                        .iter()
                                        .map(|other| readable(other))
                                        .collect::<Vec<_>>()
                                )
                            })
                            .collect(),
                    )
                }
                "readableLive" => {
                    let readable =
                        host.readable_by_thread_audience(op["thread"].as_str().unwrap(), |_| true);
                    let others = strings(&op["others"]);
                    let mut out = Vec::new();
                    for step in op["steps"].as_array().unwrap() {
                        {
                            let mut state = fake.state.borrow_mut();
                            if step.get("bots").is_some() {
                                state.bots = objs(&step["bots"]);
                            }
                            if step.get("groups").is_some() {
                                state.groups = objs(&step["groups"]);
                            }
                        }
                        out.push(json!(
                            others
                                .iter()
                                .map(|other| readable(other))
                                .collect::<Vec<_>>()
                        ));
                    }
                    Value::Array(out)
                }
                "settle" => {
                    for id in strings(&op["ids"]) {
                        let group = {
                            let state = fake.state.borrow();
                            state
                                .groups
                                .iter()
                                .find(|group| id_of(group) == id)
                                .cloned()
                        }
                        .unwrap_or_else(|| obj(&op["inline"][&id]));
                        host.settle_room_floor(&group);
                    }
                    Value::Array(std::mem::take(&mut fake.state.borrow_mut().patches))
                }
                "forget" => {
                    host.forget_visibility();
                    Value::Null
                }
                "clock" => {
                    fake.state.borrow_mut().now = now + op["plus"].as_i64().unwrap();
                    Value::Null
                }
                "setBots" => {
                    fake.state.borrow_mut().bots = objs(&op["bots"]);
                    Value::Null
                }
                "setGroups" => {
                    fake.state.borrow_mut().groups = objs(&op["groups"]);
                    Value::Null
                }
                "setReferencing" => {
                    let name = op["name"].as_str().unwrap().to_owned();
                    fake.state
                        .borrow_mut()
                        .referencing
                        .insert(name, op["threads"].clone());
                    Value::Null
                }
                "setRoutines" => {
                    fake.state.borrow_mut().routines =
                        op["routines"].as_array().map(|_| objs(&op["routines"]));
                    Value::Null
                }
                "fillOwners" => {
                    for i in fill_range(op) {
                        host.thread_owner(&format!("fill-{i}"));
                    }
                    Value::Null
                }
                "fillSets" => {
                    for i in fill_range(op) {
                        host.visible_to(&Viewer::Member {
                            email: Some(format!("fill{i}@q.io")),
                        });
                    }
                    Value::Null
                }
                "fillFiles" => {
                    let visible = host.visible_to(&viewer(&op["viewer"]));
                    for i in fill_range(op) {
                        let subject = PathSubject::Attachment(format!("fill-{i}.txt"));
                        host.subject_visible(&subject, &visible);
                    }
                    json!(fake.state.borrow().calls)
                }
                other => panic!("unknown op {other}"),
            };
            tally.check(index, &got, want);
        }
        assert_eq!(ops.len(), results.len(), "{name}: one result per step");
        let steps = tally.finish();
        total += steps;
    }
    assert!(total > 0);
}
