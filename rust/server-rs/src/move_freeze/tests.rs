//! Replays every answer `scripts/record-move-freeze.mjs` recorded from the original
//! (`tests/data/move-freeze-cases.json`) and compares exactly: the sentences, what is read from a
//! marker at start, `screen` and `refuses` for every state, and scenarios of freezing, lifting and
//! forgetting with the folder compared afterwards (names, modes, bytes, links).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::*;
use crate::test_folder::{TempFolder, apply_setup, make_dir, snapshot};

fn recorded() -> &'static Value {
    static CASES: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    CASES.get_or_init(|| {
        serde_json::from_str(include_str!("../../tests/data/move-freeze-cases.json"))
            .expect("recorded move freeze cases")
    })
}

fn cases(group: &str) -> &'static [Value] {
    recorded()[group]
        .as_array()
        .unwrap_or_else(|| panic!("group {group} is recorded"))
}

fn strings(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .expect("a list")
        .iter()
        .map(|item| item.as_str().expect("a string"))
        .collect()
}

/// The folder a case starts from, and the freeze a server started on it has.
fn started(input: &Value) -> (TempFolder, MoveFreeze) {
    let root = TempFolder::new("move-freeze");
    apply_setup(root.path(), &input["setup"]);
    let freeze = MoveFreeze::new(
        &root.path().join("data"),
        input["exportOnly"].as_bool().unwrap_or(false),
    );
    (root, freeze)
}

fn state(freeze: &MoveFreeze) -> Value {
    json!({
        "frozen": freeze.frozen(),
        "cloud": freeze.cloud(),
        "place": freeze.place(),
        "refusal": freeze.refusal(),
        "lifts": freeze.lifts(),
    })
}

fn with_turns(freeze: &MoveFreeze) -> Value {
    let mut out = state(freeze);
    out["assertTurns"] = match freeze.assert_turns() {
        Ok(()) => Value::Null,
        Err(moved) => {
            json!({ "message": moved.message, "status": moved.status, "code": moved.code })
        }
    };
    out
}

#[test]
fn the_sentences_are_the_originals() {
    let constants = &recorded()["constants"];
    assert_eq!(constants["MOVED_REFUSAL"], MOVED_REFUSAL);
    assert_eq!(constants["ENDED_REFUSAL"], ENDED_REFUSAL);
    assert_eq!(constants["HOME_SCREEN"], HOME_SCREEN);
    assert_eq!(constants["RAIL_PAGE"], RAIL_PAGE);
    let mut count = 0;
    for case in cases("movedRefusal") {
        let input = &case["input"];
        assert_eq!(
            json!(moved_refusal(input["place"].as_str())),
            case["output"],
            "movedRefusal {input}"
        );
        count += 1;
    }
    for case in cases("phoneMovedRefusal") {
        let input = &case["input"];
        assert_eq!(
            json!(phone_moved_refusal(
                input["place"].as_str(),
                input["platform"].as_str().unwrap()
            )),
            case["output"],
            "phoneMovedRefusal {input}"
        );
        count += 1;
    }
    assert_eq!(count, 14 + 112);
}

#[test]
fn a_marker_is_read_at_start_as_the_original_reads_it() {
    let mut count = 0;
    for case in cases("readAtStart") {
        let (root, freeze) = started(&case["input"]);
        let name = &case["name"];
        assert_eq!(with_turns(&freeze), case["output"]["first"], "{name}");
        assert!(case["output"]["steps"].as_array().unwrap().is_empty());
        assert_eq!(snapshot(root.path()), case["output"]["after"], "{name}");
        count += 1;
    }
    assert_eq!(count, 216);
}

/// `refuses` for one recorded state and method, by the port's rule or by a changed one.
fn refuses_differs(rule: impl Fn(&MoveFreeze, &str, &str) -> Option<String>) -> usize {
    let paths = strings(&recorded()["refusePaths"]);
    let mut differs = 0;
    let mut count = 0;
    for case in cases("refuses") {
        let (_root, freeze) = started(&case["input"]);
        let method = case["input"]["method"].as_str().unwrap();
        let answers = case["output"].as_array().unwrap();
        assert_eq!(answers.len(), paths.len());
        for (path, answer) in paths.iter().zip(answers) {
            if json!(rule(&freeze, method, path)) != *answer {
                differs += 1;
            }
            count += 1;
        }
    }
    assert_eq!(count, 7_540);
    differs
}

#[test]
fn a_frozen_server_refuses_what_the_original_refuses() {
    assert_eq!(
        refuses_differs(|freeze, method, path| freeze.refuses(method, path)),
        0
    );
}

/// The control: one changed rule makes the replay fail. JavaScript's `toUpperCase` turns `ſ` into
/// `S` and `ı` into `I`, so the original reads `opt\u{131}ons` as a read and lets a frozen copy take
/// its screen lease on `po\u{17f}t`; a port that upper-cased ASCII letters only would differ on
/// those recorded answers.
#[test]
fn control_ascii_only_upper_case_is_caught() {
    let differs = refuses_differs(|freeze, method, path| {
        if !freeze.frozen {
            return None;
        }
        let method = method.to_ascii_uppercase();
        if !freeze.export_only && method == "POST" && path == LENT_SCREEN {
            return None;
        }
        if matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS")
            || STILL_CHANGES.iter().any(|begin| path.starts_with(begin))
        {
            return None;
        }
        freeze.refusal()
    });
    assert!(differs > 0, "the changed rule must not pass");
}

#[test]
fn a_frozen_copy_shows_its_home_screen_where_the_original_does() {
    let paths = strings(&recorded()["screenPaths"]);
    let mut count = 0;
    for case in cases("screen") {
        let (_root, freeze) = started(&case["input"]);
        let answers = case["output"].as_array().unwrap();
        assert_eq!(answers.len(), paths.len());
        for (path, answer) in paths.iter().zip(answers) {
            assert_eq!(
                json!(freeze.screen(path)),
                *answer,
                "{} {path:?}",
                case["name"]
            );
            count += 1;
        }
    }
    assert_eq!(count, 285);
}

#[test]
fn freezing_lifting_and_forgetting_leave_the_folder_as_the_original_leaves_it() {
    let mut count = 0;
    for case in cases("scenarios") {
        let name = &case["name"];
        let input = &case["input"];
        let (root, mut freeze) = started(input);
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let warns: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = warns.clone();
        freeze.warn_to(move |line| sink.lock().unwrap().push(line.to_owned()));
        assert_eq!(with_turns(&freeze), case["output"]["first"], "{name}");
        count += 1;
        let mut now = recorded()["now"].as_i64().unwrap();
        let ops = input["ops"].as_array().unwrap();
        let steps = case["output"]["steps"].as_array().unwrap();
        assert_eq!(ops.len(), steps.len());
        for (op, step) in ops.iter().zip(steps) {
            // `Ok` is the original's result, `Err` what it threw: the message of a schedule's own
            // error, or only "it threw" for what the file system said.
            let result: Result<Value, Value> = match op["op"].as_str().unwrap() {
                "state" => Ok(with_turns(&freeze)),
                "hold" => {
                    let act = |step: &'static str| {
                        let calls = calls.clone();
                        let label = format!("{}.{step}", op["name"].as_str().unwrap());
                        let fails = op[format!("{step}Fails")].as_str().map(str::to_owned);
                        move || {
                            calls.lock().unwrap().push(label.clone());
                            fails.clone().map_or(Ok(()), Err)
                        }
                    };
                    freeze
                        .hold(act("start"), act("stop"))
                        .map(|()| Value::Null)
                        .map_err(Value::String)
                }
                "freeze" => freeze
                    .freeze(op["cloud"].as_str(), op["named"].as_str(), now)
                    .map(|()| Value::Null)
                    .map_err(|_| Value::Bool(true)),
                "forget" => freeze
                    .forget()
                    .map(Value::Bool)
                    .map_err(|_| Value::Bool(true)),
                "unfreeze" => freeze
                    .unfreeze()
                    .map(Value::Bool)
                    .map_err(|_| Value::Bool(true)),
                "write" => {
                    let path = root.path().join(op["path"].as_str().unwrap());
                    make_dir(path.parent().unwrap());
                    std::fs::write(path, op["text"].as_str().unwrap()).expect("write");
                    Ok(Value::Null)
                }
                "remove" => {
                    let path = root.path().join(op["path"].as_str().unwrap());
                    assert!(path.starts_with(root.path()));
                    std::fs::remove_file(path).expect("remove");
                    Ok(Value::Null)
                }
                "setNow" => {
                    now = op["now"].as_i64().unwrap();
                    Ok(Value::Null)
                }
                "snapshot" => Ok(snapshot(root.path())),
                other => panic!("unknown op {other}"),
            };
            let mut got = state(&freeze);
            match result {
                Ok(result) => got["result"] = result,
                Err(thrown) => got["throws"] = thrown,
            }
            got["calls"] = json!(std::mem::take(&mut *calls.lock().unwrap()));
            got["warns"] = json!(std::mem::take(&mut *warns.lock().unwrap()));
            assert_eq!(got, *step, "{name}: {op}");
            count += 1;
        }
        assert_eq!(snapshot(root.path()), case["output"]["after"], "{name}");
    }
    assert_eq!(count, 195);
}

/// The recorder's managers: lists given by the case, a log of every call, failures by key.
struct Scripted<'a> {
    managers: &'a Value,
    calls: Vec<String>,
}

impl Scripted<'_> {
    fn list(&mut self, kind: &str) -> Option<Vec<Switch>> {
        let listed = self.managers[kind].as_array()?;
        self.calls.push(format!("list {kind}"));
        Some(
            listed
                .iter()
                .map(|item| Switch {
                    id: item["id"].as_str().unwrap().to_owned(),
                    on: item["on"].as_bool().unwrap(),
                })
                .collect(),
        )
    }

    fn off(&mut self, kind: &str, id: &str, patch: bool) -> Result<(), String> {
        self.calls.push(if patch {
            format!("{kind} {id} {{\"enabled\":false}}")
        } else {
            format!("{kind} {id}")
        });
        match self.managers["fails"][format!("{kind}:{id}")].as_str() {
            Some(why) => Err(why.to_owned()),
            None => Ok(()),
        }
    }
}

impl MoveAutomations for Scripted<'_> {
    fn routines(&mut self) -> Option<Vec<Switch>> {
        self.list("routine")
    }
    fn routine_off(&mut self, id: &str) -> Result<(), String> {
        self.off("routine", id, true)
    }
    fn calls(&mut self) -> Option<Vec<Switch>> {
        self.list("call")
    }
    fn call_off(&mut self, id: &str) -> Result<(), String> {
        self.off("call", id, false)
    }
    fn webhooks(&mut self) -> Option<Vec<Switch>> {
        self.list("webhook")
    }
    fn webhook_off(&mut self, id: &str) -> Result<(), String> {
        self.off("webhook", id, true)
    }
    fn app_events(&mut self) -> Option<Vec<Switch>> {
        self.list("app-event")
    }
    fn app_event_off(&mut self, id: &str) -> Result<(), String> {
        self.off("app-event", id, true)
    }
    fn waits(&mut self) -> Option<Vec<Waiting>> {
        let listed = self.managers["wait"].as_array()?;
        self.calls.push("list wait".to_owned());
        Some(
            listed
                .iter()
                .map(|item| Waiting {
                    id: item["id"].as_str().unwrap().to_owned(),
                    bot_id: item["botId"].as_str().unwrap().to_owned(),
                })
                .collect(),
        )
    }
    fn cancel_wait(&mut self, id: &str, bot_id: &str) -> Result<bool, String> {
        self.calls.push(format!("wait {id} {bot_id}"));
        if let Some(why) = self.managers["fails"][format!("wait:{id}")].as_str() {
            return Err(why.to_owned());
        }
        let ended = self.managers["ended"].as_array();
        Ok(!ended.is_some_and(|ended| ended.iter().any(|gone| gone == id)))
    }
}

#[test]
fn automations_are_switched_off_in_the_originals_order() {
    let mut count = 0;
    for case in cases("switchAutomationsOff") {
        let input = &case["input"];
        let only: Option<HashSet<String>> = input.get("only").map(|only| {
            strings(only)
                .into_iter()
                .map(str::to_owned)
                .collect::<HashSet<_>>()
        });
        let mut scripted = Scripted {
            managers: &input["managers"],
            calls: Vec::new(),
        };
        let mut warns = Vec::new();
        let done = switch_automations_off(&mut scripted, only.as_ref(), &mut |line| {
            warns.push(line.to_owned());
        });
        assert_eq!(
            json!({ "done": done, "calls": scripted.calls, "warns": warns }),
            case["output"],
            "{}",
            case["name"]
        );
        count += 1;
    }
    assert_eq!(count, 14);
}

/// What `forget` deletes is named by the data directory's own listing: nothing outside it can be
/// named, and a link inside it is unlinked, never followed.
#[test]
fn forget_never_reaches_outside_the_data_directory() {
    let root = TempFolder::new("move-freeze");
    apply_setup(
        root.path(),
        &json!([
            { "path": "outside/keep.txt", "text": "kept" },
            { "path": "outside/folder/deep/keep.txt", "text": "kept" },
            { "path": "data/moved.json", "text": "{}" },
            { "path": "data/bots.json", "text": "[]" },
            { "path": "data/out-file", "link": "../outside/keep.txt" },
            { "path": "data/out-folder", "link": "../outside/folder" },
            { "path": "data/up", "link": ".." },
            { "path": "data/absolute", "link": root.path().join("outside").to_str().unwrap() },
            { "path": "data/workspaces/b/out", "link": "../../../outside/folder" },
        ]),
    );
    let before = snapshot(&root.path().join("outside"));
    let freeze = MoveFreeze::new(&root.path().join("data"), false);
    assert!(freeze.forget().expect("forget"));
    assert_eq!(snapshot(&root.path().join("outside")), before);
    assert_eq!(
        snapshot(&root.path().join("data")),
        json!([{ "path": "moved.json", "mode": "644", "text": "{}" }])
    );
}
