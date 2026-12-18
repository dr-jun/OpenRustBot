//! `server/usage-attribution.ts`: who a usage row was spent for, and in which department.
//!
//! A routine's row names the person who wrote the routine (on a Team Cloud), and work a teammate
//! did for a delegating turn names the person whose turn started the job, followed down the trace's
//! parent links; the department is the bot's when the row is booked, so moving a bot later never
//! rewrites what was spent. The last 5,000 turns' people are remembered, the one remembered
//! longest ago forgotten first; naming a turn again makes it the newest.
//!
//! A row is the original's `UsageRow` as a JSON object: every key it has is kept, in its place;
//! `trigger` is replaced where it stands and `section` is set where it stands or added last.
//!
//! Who calls it (not wired here): the usage ledger as it books a row (`server/index.ts`:
//! `createUsageAttribution({ section, routineWriter, threadTrigger })`); `personOf` is read by the
//! ledger's summaries and CSV (`server/usage-ledger.ts`).

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value};

use crate::js::{trim, truthy};

/// `REMEMBERED_TURNS`.
pub const REMEMBERED_TURNS: usize = 5_000;

/// `UsageAttributionDeps`.
pub trait UsageAttributionDeps {
    /// The bot's department now; blank or missing is none.
    fn section(&self, bot_id: &str) -> Option<String>;
    /// The email of the person who wrote the routine, when known.
    fn routine_writer(&self, routine_id: &str) -> Option<String>;
    /// What started the conversation's current turn: a parent still running has no row yet. The
    /// original's dependency is optional; without it this answers none.
    fn thread_trigger(&self, _thread_id: &str) -> Option<Map<String, Value>> {
        None
    }
}

/// `personOf`: the person a row was spent for, if any (the trigger's `email`).
pub fn person_of(trigger: &Map<String, Value>) -> Option<&Value> {
    trigger.get("email")
}

/// `createUsageAttribution(deps)`: [`UsageAttribution::attribute`] is the function it returns.
pub struct UsageAttribution<D> {
    deps: D,
    /// Turn id to (person, when it was remembered).
    turn_person: HashMap<String, (Value, u64)>,
    /// When each remembered turn was remembered, oldest first.
    order: BTreeMap<u64, String>,
    clock: u64,
}

impl<D: UsageAttributionDeps> UsageAttribution<D> {
    pub fn new(deps: D) -> Self {
        Self {
            deps,
            turn_person: HashMap::new(),
            order: BTreeMap::new(),
            clock: 0,
        }
    }

    /// `remember`: a turn and its person, as the newest; past the limit the oldest is forgotten.
    fn remember(&mut self, turn_id: Option<&str>, email: Option<&Value>) {
        let (Some(turn_id), Some(email)) = (turn_id, email) else {
            return;
        };
        if turn_id.is_empty() || !truthy(Some(email)) {
            return;
        }
        if let Some((_, at)) = self.turn_person.remove(turn_id) {
            self.order.remove(&at);
        }
        self.clock += 1;
        self.turn_person
            .insert(turn_id.to_owned(), (email.clone(), self.clock));
        self.order.insert(self.clock, turn_id.to_owned());
        if self.turn_person.len() > REMEMBERED_TURNS
            && let Some((_, oldest)) = self.order.pop_first()
        {
            self.turn_person.remove(&oldest);
        }
    }

    /// The row with its person and department.
    pub fn attribute(&mut self, row: &Map<String, Value>) -> Map<String, Value> {
        let bot_id = row.get("botId").and_then(Value::as_str).unwrap_or_default();
        let section = self
            .deps
            .section(bot_id)
            .map(|section| trim(&section).to_owned())
            .filter(|section| !section.is_empty());
        let mut trigger = row
            .get("trigger")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let kind = trigger.get("kind").and_then(Value::as_str);
        let has_email = truthy(trigger.get("email"));
        let routine_id = trigger.get("routineId").filter(|id| truthy(Some(id)));
        let parent = row.get("parent").filter(|parent| truthy(Some(parent)));
        if kind == Some("routine") && !has_email && routine_id.is_some() {
            let writer = routine_id
                .and_then(Value::as_str)
                .and_then(|id| self.deps.routine_writer(id))
                .filter(|email| !email.is_empty());
            if let Some(email) = writer {
                trigger.insert("email".into(), Value::String(email));
            }
        } else if kind != Some("user") && kind != Some("routine") && !has_email && parent.is_some()
        {
            // A teammate can finish before the turn that delegated to it is booked.
            let parent_field = |key: &str| {
                parent
                    .and_then(|parent| parent.get(key))
                    .and_then(Value::as_str)
            };
            let parent_trigger =
                parent_field("threadId").and_then(|id| self.deps.thread_trigger(id));
            let email = parent_field("turnId")
                .and_then(|id| self.turn_person.get(id))
                .map(|(email, _)| email.clone())
                .or_else(|| parent_trigger.as_ref().and_then(person_of).cloned());
            if let Some(email) = email.filter(|email| truthy(Some(email))) {
                trigger.insert("email".into(), email);
            }
        }
        let turn_id = row.get("turnId").and_then(Value::as_str);
        let person = person_of(&trigger).cloned();
        self.remember(turn_id, person.as_ref());
        let mut out = row.clone();
        out.insert("trigger".into(), Value::Object(trigger));
        if let Some(section) = section {
            out.insert("section".into(), Value::String(section));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixed;

    impl UsageAttributionDeps for Fixed {
        fn section(&self, bot_id: &str) -> Option<String> {
            (bot_id == "b1").then(|| " Sales ".to_owned())
        }
        fn routine_writer(&self, routine_id: &str) -> Option<String> {
            (routine_id == "r1").then(|| "writer@x.test".to_owned())
        }
    }

    fn row(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn a_teammates_row_names_the_person_of_the_turn_that_delegated() {
        let mut attribution = UsageAttribution::new(Fixed);
        let routine = attribution.attribute(&row(json!({ "botId": "b1", "trigger": { "kind": "routine", "routineId": "r1" }, "turnId": "t1" })));
        assert_eq!(
            Value::Object(routine),
            json!({ "botId": "b1", "trigger": { "kind": "routine", "routineId": "r1", "email": "writer@x.test" }, "turnId": "t1", "section": "Sales" })
        );
        let teammate = attribution.attribute(&row(json!({ "botId": "b2", "trigger": { "kind": "delegation" }, "parent": { "threadId": "x", "turnId": "t1" } })));
        assert_eq!(teammate["trigger"]["email"], "writer@x.test");
    }
}
