//! The original's recorded answers for the failures it knows by their words
//! (`tests/data/error-cases.json`, written by `scripts/record-errors.mjs`), and the one test that
//! replays every one of them against the ports: [`crate::js_text`], [`crate::notices`],
//! [`crate::routine_lines`], [`crate::engine_errors`], [`crate::retry`], [`crate::claude_limits`],
//! [`crate::host_fault`] and [`crate::routine_recovery`].
//!
//! How the file is laid out:
//!
//! - `texts`: every text asked about. `byText[name][i]` is the answer for `texts[i]`;
//!   `byBaseText[name][i]` for the first `baseTexts` of them; `byFourthText[name][i]` for every
//!   fourth of those.
//! - `matrices[name]`: `out[r][c]` is the answer for `texts[rows[r]]` and `cols[c]`.
//! - `cases[name]`: `{ args, out }` rows; no `out` where the original answered `undefined`.
//! - `{"absent":true}` stands for an argument or property that was not given, and
//!   `{"echo":true}` for an answer that is the text asked about, unchanged.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

use crate::js::Obj;

/// The recording, and what of it has been replayed so far.
pub(crate) struct Recorded {
    data: Value,
    replayed: RefCell<BTreeSet<String>>,
    compared: RefCell<usize>,
    wrong: RefCell<Vec<String>>,
    known: RefCell<BTreeSet<usize>>,
}

/// Answers that differ from the original's for a reason outside these ports, by the list they are
/// in and a piece of what was asked. Empty: every recorded answer matches.
const KNOWN_DIFFERENCES: [(&str, &str, &str); 0] = [];

/// Whether two values are the same to the character: the same keys in the same order, and numbers
/// by their value (the file writes `1e+21` where Rust writes `1e21`).
pub(crate) fn same(got: &Value, want: &Value) -> bool {
    match (got, want) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|((ka, va), (kb, vb))| ka == kb && same(va, vb))
        }
        _ => got == want,
    }
}

/// `{"absent":true}`: not given.
pub(crate) fn absent(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.len() == 1 && map.get("absent") == Some(&Value::Bool(true)))
}

/// A string argument; none for one not given or `null`.
pub(crate) fn opt_str(value: &Value) -> Option<&str> {
    value.as_str()
}

/// A number argument; none for one not given or `null`.
pub(crate) fn opt_f64(value: &Value) -> Option<f64> {
    value.as_f64()
}

/// An argument as the original was given it: no property that was not given, at any depth. None
/// for an argument that was itself not given.
pub(crate) fn real(value: &Value) -> Option<Value> {
    if absent(value) {
        return None;
    }
    Some(match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| real(item).unwrap_or(Value::Null))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .filter_map(|(key, item)| Some((key.clone(), real(item)?)))
                .collect(),
        ),
        other => other.clone(),
    })
}

/// [`real`] for an argument that is an object or not given.
pub(crate) fn real_obj(value: &Value) -> Option<Obj> {
    match real(value) {
        Some(Value::Object(map)) => Some(map),
        _ => None,
    }
}

impl Recorded {
    pub(crate) fn load() -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("data")
            .join("error-cases.json");
        let data = serde_json::from_str(&std::fs::read_to_string(path).expect("error-cases.json"))
            .expect("valid JSON");
        Self {
            data,
            replayed: RefCell::default(),
            compared: RefCell::new(0),
            wrong: RefCell::default(),
            known: RefCell::default(),
        }
    }

    pub(crate) fn constants(&self) -> &Value {
        &self.data["constants"]
    }

    /// The time zone the original's computer was in while it was recorded.
    pub(crate) fn host_zone(&self) -> &str {
        self.data["hostTimeZone"].as_str().expect("hostTimeZone")
    }

    /// The moment the recording took as "now", in epoch milliseconds.
    pub(crate) fn now(&self) -> f64 {
        self.data["now"].as_f64().expect("now")
    }

    pub(crate) fn catalog(&self, name: &str) -> &Obj {
        self.data[name].as_object().expect("a catalog")
    }

    pub(crate) fn fixtures(&self, name: &str) -> &Vec<Value> {
        self.data["fixtures"][name].as_array().expect("fixtures")
    }

    fn texts(&self) -> Vec<&str> {
        self.data["texts"]
            .as_array()
            .expect("texts")
            .iter()
            .map(|text| text.as_str().expect("a text"))
            .collect()
    }

    /// The rows of one list, marked as replayed.
    pub(crate) fn section(&self, group: &str, name: &str) -> &Vec<Value> {
        self.replayed.borrow_mut().insert(format!("{group}.{name}"));
        self.data[group][name]
            .as_array()
            .unwrap_or_else(|| panic!("no recorded {group}.{name}"))
    }

    fn check(&self, place: &str, asked: &dyn Fn() -> String, got: &Value, want: &Value) {
        *self.compared.borrow_mut() += 1;
        if let Some(known) = KNOWN_DIFFERENCES
            .iter()
            .position(|(at, text, _)| *at == place && asked().contains(text))
        {
            assert!(
                !same(got, want),
                "{place}: no longer differs: {}",
                KNOWN_DIFFERENCES[known].2
            );
            self.known.borrow_mut().insert(known);
            return;
        }
        if !same(got, want) {
            let mut wrong = self.wrong.borrow_mut();
            if wrong.iter().filter(|line| line.starts_with(place)).count() < 4 {
                let asked: String = asked().chars().take(300).collect();
                wrong.push(format!(
                    "{place}: asked {asked}\n     got {got}\n    want {want}"
                ));
            } else if wrong.iter().filter(|line| line.starts_with(place)).count() == 4 {
                wrong.push(format!("{place}: and more"));
            }
        }
    }

    fn over<'a>(
        &'a self,
        group: &str,
        name: &str,
        texts: impl Iterator<Item = &'a str>,
        answer: impl Fn(&str) -> Value,
    ) {
        let recorded = self.section(group, name);
        let place = format!("{group}.{name}");
        let mut asked = 0;
        for (text, want) in texts.zip(recorded) {
            asked += 1;
            let got = answer(text);
            let want = if want.get("echo") == Some(&Value::Bool(true)) {
                &Value::String(text.to_owned())
            } else {
                want
            };
            self.check(&place, &|| format!("{text:?}"), &got, want);
        }
        assert_eq!(asked, recorded.len(), "{place}: as many answers as texts");
    }

    /// One answer for every text.
    pub(crate) fn by_text(&self, name: &str, answer: impl Fn(&str) -> Value) {
        self.over("byText", name, self.texts().into_iter(), answer);
    }

    /// One answer for every base text.
    pub(crate) fn by_base_text(&self, name: &str, answer: impl Fn(&str) -> Value) {
        let base = self.data["baseTexts"].as_u64().expect("baseTexts") as usize;
        self.over(
            "byBaseText",
            name,
            self.texts().into_iter().take(base),
            answer,
        );
    }

    /// One answer for every fourth base text.
    pub(crate) fn by_fourth_text(&self, name: &str, answer: impl Fn(&str) -> Value) {
        let base = self.data["baseTexts"].as_u64().expect("baseTexts") as usize;
        let fourth = self.texts().into_iter().take(base).step_by(4);
        self.over("byFourthText", name, fourth, answer);
    }

    /// One answer for each text of `rows` with each of `cols`.
    pub(crate) fn matrix(&self, name: &str, answer: impl Fn(&str, &Value) -> Value) {
        self.replayed
            .borrow_mut()
            .insert(format!("matrices.{name}"));
        let matrix = &self.data["matrices"][name];
        let texts = self.texts();
        let cols = matrix["cols"].as_array().expect("cols");
        let place = format!("matrices.{name}");
        for (row, out) in matrix["rows"]
            .as_array()
            .expect("rows")
            .iter()
            .zip(matrix["out"].as_array().expect("out"))
        {
            let text = texts[row.as_u64().expect("a row") as usize];
            for (col, want) in cols.iter().zip(out.as_array().expect("a row of answers")) {
                let got = answer(text, col);
                self.check(&place, &|| format!("{text:?} with {col}"), &got, want);
            }
        }
    }

    /// One answer for each row's `args`; none where the original answered `undefined`.
    pub(crate) fn cases(&self, name: &str, answer: impl Fn(&[Value]) -> Option<Value>) {
        let place = format!("cases.{name}");
        for row in self.section("cases", name) {
            assert!(
                row.get("throws").is_none(),
                "{place}: the original threw: {row}"
            );
            let args = row["args"].as_array().expect("args");
            // `undefined` and `null` are told apart: a row without `out` wants no answer.
            let got = answer(args);
            self.check(
                &place,
                &|| row["args"].to_string(),
                &serde_json::json!({ "out": got }),
                &serde_json::json!({ "out": row.get("out") }),
            );
        }
    }

    /// As [`Self::cases`], for a call that changes what it is given: the answer is everything the
    /// row recorded beside its `args` (`out`, and what the call left of its arguments).
    pub(crate) fn cases_whole(&self, name: &str, answer: impl Fn(&[Value]) -> Value) {
        let place = format!("cases.{name}");
        for row in self.section("cases", name) {
            let args = row["args"].as_array().expect("args");
            let want: Obj = row
                .as_object()
                .expect("a row")
                .iter()
                .filter(|(key, _)| key.as_str() != "args")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            self.check(
                &place,
                &|| row["args"].to_string(),
                &answer(args),
                &Value::Object(want),
            );
        }
    }

    /// Fails with what differed, and with any list of the file no port replayed.
    fn finish(self) {
        let mut all = BTreeSet::new();
        for group in ["byText", "byBaseText", "byFourthText", "matrices", "cases"] {
            for name in self.data[group].as_object().expect("a group").keys() {
                all.insert(format!("{group}.{name}"));
            }
        }
        let replayed = self.replayed.borrow();
        let missed: Vec<_> = all.difference(&replayed).collect();
        let wrong = self.wrong.borrow();
        assert!(
            wrong.is_empty(),
            "{} answers differ from the original's:\n{}",
            wrong.len(),
            wrong.join("\n")
        );
        assert!(missed.is_empty(), "recorded and not replayed: {missed:?}");
        assert_eq!(
            self.known.borrow().len(),
            KNOWN_DIFFERENCES.len(),
            "a known difference that no recorded case reached"
        );
        let total = self.data["audit"]["total"].as_u64().expect("audit.total") as usize;
        let compared = *self.compared.borrow();
        assert_eq!(compared, total, "answers compared, of those recorded");
        eprintln!(
            "replayed {} lists of the recording: {compared} answers compared, {} of them a known difference",
            replayed.len(),
            self.known.borrow().len()
        );
    }
}

#[test]
fn matches_every_recorded_oracle_error_case() {
    let data = Recorded::load();
    crate::notices::tests::replay(&data);
    crate::routine_lines::tests::replay(&data);
    crate::retry::tests::replay(&data);
    crate::engine_errors::tests::replay(&data);
    crate::claude_limits::tests::replay(&data);
    crate::host_fault::tests::replay(&data);
    crate::routine_recovery::tests::replay(&data);
    data.finish();
}
