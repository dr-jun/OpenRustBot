//! Replays every answer `scripts/record-k003.mjs` recorded from the original
//! (`tests/data/k003-cases.json`, package K003: team and per-bot access control) and compares
//! exactly, as JSON text, so the order of an object's keys counts too.
//!
//! The store, routines, a Team Cloud's audiences, the route behind `message_person` and a person's
//! own reach are fakes made from each case's data, built as the recorder builds its own. A string
//! the original held with half a surrogate pair is recorded with U+FFFD in its place, as the port
//! holds it, so those cases compare like any other.

mod access_cases;
mod host_cases;
mod rules_cases;

use std::sync::OnceLock;

use serde_json::Value;

use crate::js::{Obj, is_undefined};

fn recorded() -> &'static Value {
    static CASES: OnceLock<Value> = OnceLock::new();
    CASES.get_or_init(|| {
        serde_json::from_str(include_str!("../../tests/data/k003-cases.json"))
            .expect("recorded K003 cases")
    })
}

fn cases(group: &str) -> &'static [Value] {
    recorded()[group]
        .as_array()
        .unwrap_or_else(|| panic!("group {group} is recorded"))
}

/// The one row of a group that records a fixture.
fn fixture(group: &str) -> &'static Value {
    &cases(group)[0]
}

/// Counts the cases of a group and keeps the first few that differ.
struct Tally {
    group: &'static str,
    cases: usize,
    differ: usize,
    first: Vec<String>,
}

fn short(text: &str) -> String {
    if text.chars().count() <= 600 {
        return text.to_owned();
    }
    let head: String = text.chars().take(600).collect();
    format!("{head}…")
}

impl Tally {
    fn new(group: &'static str) -> Self {
        Self {
            group,
            cases: 0,
            differ: 0,
            first: Vec::new(),
        }
    }

    fn check(&mut self, index: usize, got: &Value, want: &Value) {
        self.cases += 1;
        let got = serde_json::to_string(got).expect("json");
        let want = serde_json::to_string(want).expect("json");
        if got != want {
            self.differ += 1;
            if self.first.len() < 8 {
                self.first.push(format!(
                    "{} #{index}:\n  got  {}\n  want {}",
                    self.group,
                    short(&got),
                    short(&want)
                ));
            }
        }
    }

    fn finish(self) -> usize {
        assert!(
            self.differ == 0,
            "{} of {} recorded cases of {} differ:\n{}",
            self.differ,
            self.cases,
            self.group,
            self.first.join("\n")
        );
        assert!(self.cases > 0, "{} has cases", self.group);
        self.cases
    }
}

/// A recorded input: the `undefined` marker as none.
fn opt(value: &Value) -> Option<&Value> {
    (!is_undefined(value)).then_some(value)
}

fn opt_str(value: &Value) -> Option<&str> {
    opt(value).and_then(Value::as_str)
}

fn or_null<T: Into<Value>>(value: Option<T>) -> Value {
    value.map_or(Value::Null, Into::into)
}

fn obj(value: &Value) -> Obj {
    value.as_object().cloned().expect("an object")
}

fn objs(value: &Value) -> Vec<Obj> {
    value
        .as_array()
        .map(|items| items.iter().map(obj).collect())
        .unwrap_or_default()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("a list")
        .iter()
        .map(|item| item.as_str().expect("a string").to_owned())
        .collect()
}

/// A recorded index into a list.
fn idx(value: &Value) -> usize {
    value.as_u64().expect("an index") as usize
}

/// Every recorded group is replayed by one of the tests above.
#[test]
fn every_recorded_group_is_replayed() {
    let replayed = [
        "parseAudience",
        "audienceParts",
        "mayRead",
        "audienceIncludes",
        "layerId",
        "layer",
        "threadAudienceFrom",
        "teamToolsFailed",
        "failedCustomMcp",
        "teamToolsConstants",
        "personArgs",
        "callPersonTool",
        "personToolConstants",
        "levels",
        "accessFromVisibility",
        "visibilityFromAccess",
        "sharedLevel",
        "sameAccess",
        "parseBotAccess",
        "accessOf",
        "memberLevel",
        "storedVisibility",
        "audiencePairs",
        "narrowestAudience",
        "roomFeeds",
        "newBotSharing",
        "sharedAsMaker",
        "newBotOwner",
        "viewerFor",
        "ownersWorld",
        "setReportsTo",
        "setCreatedBy",
        "forgetMember",
        "ownerEmail",
        "reachBots",
        "reachLookedAfter",
        "reach",
        "peerConstants",
        "isLinkedId",
        "roomAccessWorld",
        "roomHandoffProblemAnswers",
        "roomHandoffProblem",
        "roomHandoffTargetAnswers",
        "roomHandoffTarget",
        "roomRootProblem",
        "laneRoomThread",
        "roomTalksGroups",
        "roomTalks",
        "roomSetupPending",
        "roomConstants",
        "visibleSetWorlds",
        "visibleSet",
        "pathSubject",
        "visibilityHostPools",
        "visibilityHost",
    ];
    let recorded: Vec<&str> = recorded()
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .filter(|key| *key != "meta")
        .collect();
    assert_eq!(recorded, replayed);
}
