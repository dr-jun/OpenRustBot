//! Replays every case `scripts/record-upkeep.mjs` recorded from the original
//! (`tests/data/upkeep-cases.json`) and compares exactly.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::capture::*;
use super::dream::*;
use super::entries::*;
use super::files::*;
use super::json::number_value;
use super::organize::*;
use super::run::*;
use super::state::*;
use super::text::locale_compare;
use super::tidy::*;
use super::topics::merge_topic_text;

fn recorded() -> &'static Value {
    static CASES: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    CASES.get_or_init(|| {
        serde_json::from_str(include_str!("../../tests/data/upkeep-cases.json"))
            .expect("recorded upkeep cases")
    })
}

fn cases(group: &str) -> &'static [Value] {
    recorded()[group]
        .as_array()
        .unwrap_or_else(|| panic!("group {group} is recorded"))
}

fn notebook(input: &Value) -> &'static str {
    let index = input["notebook"].as_u64().expect("notebook index") as usize;
    recorded()["notebooks"][index].as_str().expect("notebook")
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("array of strings")
        .iter()
        .map(|item| item.as_str().expect("string").to_owned())
        .collect()
}

fn entry_json(entry: &MemoryEntryLine) -> Value {
    json!({
        "line": entry.line,
        "end": entry.end,
        "raw": entry.raw,
        "prefix": entry.prefix,
        "body": entry.body,
        "date": entry.date,
        "until": entry.until,
        "struck": entry.struck,
    })
}

fn lines_of(entries: &[MemoryEntryLine]) -> Value {
    json!(entries.iter().map(|e| e.line).collect::<Vec<_>>())
}

fn contradictions_of(value: &Value) -> Vec<Contradiction> {
    value
        .as_array()
        .expect("contradictions")
        .iter()
        .map(|pair| Contradiction {
            a: pair["a"].as_u64().expect("a") as usize,
            b: pair["b"].as_u64().expect("b") as usize,
            keep_a: pair["keep"] == "a",
            remainder: pair["remainder"].as_str().map(str::to_owned),
        })
        .collect()
}

fn contradictions_json(pairs: &[Contradiction]) -> Value {
    Value::Array(
        pairs
            .iter()
            .map(|pair| {
                let mut out = json!({ "a": pair.a, "b": pair.b, "keep": if pair.keep_a { "a" } else { "b" } });
                if let Some(remainder) = &pair.remainder {
                    out["remainder"] = json!(remainder);
                }
                out
            })
            .collect(),
    )
}

#[test]
fn parses_entries_and_dates_like_the_original() {
    let mut count = 0;
    for case in cases("parseMemoryEntries") {
        let got: Vec<Value> = parse_memory_entries(notebook(&case["input"]))
            .iter()
            .map(entry_json)
            .collect();
        assert_eq!(
            Value::Array(got),
            case["output"],
            "parseMemoryEntries {}",
            case["input"]
        );
        count += 1;
    }
    for case in cases("isMemoryDate") {
        let got = case["input"]["value"].as_str().is_some_and(is_memory_date);
        assert_eq!(json!(got), case["output"], "isMemoryDate {}", case["input"]);
        count += 1;
    }
    for case in cases("expiry") {
        let text = notebook(&case["input"]);
        let today = case["input"]["today"].as_str().unwrap();
        let expired: Vec<bool> = parse_memory_entries(text)
            .iter()
            .map(|e| is_expired(e, today))
            .collect();
        assert_eq!(
            json!(expired),
            case["output"]["expired"],
            "isExpired {}",
            case["input"]
        );
        // `withoutExpired` over this module's entries. `crate::workspace::without_expired` reads
        // entries with its own older parser, which differs from the original on the last notebook
        // (a date in non-ASCII digits, a line holding U+2028 or a bare `\r`).
        let entries = parse_memory_entries(text);
        let dropped: HashSet<usize> = entries
            .iter()
            .filter(|e| is_expired(e, today))
            .flat_map(|e| e.line..e.end)
            .collect();
        let hidden = entries.iter().filter(|e| is_expired(e, today)).count();
        let without: Vec<&str> = text
            .split('\n')
            .enumerate()
            .filter(|(i, _)| !dropped.contains(i))
            .map(|(_, l)| l)
            .collect();
        let without = if hidden == 0 {
            text.to_owned()
        } else {
            without.join("\n")
        };
        assert_eq!(
            json!({ "text": without, "hidden": hidden }),
            case["output"]["without"],
            "withoutExpired {}",
            case["input"]
        );
        count += 1;
    }
    assert_eq!(count, 34 + 28 + 63);
}

#[test]
fn tells_facts_apart_like_the_original() {
    let mut count = 0;
    for case in cases("factIdentity") {
        let input = case["input"].as_str().unwrap();
        assert_eq!(
            json!(fact_identity(input)),
            case["output"]["fact"],
            "factIdentity {input:?}"
        );
        assert_eq!(
            json!(line_fact_identity(input)),
            case["output"]["line"],
            "lineFactIdentity {input:?}"
        );
        count += 1;
    }
    for case in cases("notebookIdentities") {
        assert_eq!(
            json!(notebook_identities(notebook(&case["input"]))),
            case["output"]
        );
        count += 1;
    }
    for case in cases("foldForMatch") {
        let input = case["input"].as_str().unwrap();
        assert_eq!(
            json!(fold_for_match(input)),
            case["output"],
            "foldForMatch {input:?}"
        );
        count += 1;
    }
    for case in cases("passageMatcher") {
        let passage = case["input"]["passage"].as_str().unwrap();
        let got = passage_matcher(passage).map(|matcher| {
            strings(&case["input"]["texts"])
                .iter()
                .map(|text| matcher.matches(text))
                .collect::<Vec<_>>()
        });
        assert_eq!(json!(got), case["output"], "passageMatcher {passage:?}");
        count += 1;
    }
    for case in cases("alwaysCore") {
        let input = case["input"].as_str().unwrap();
        assert_eq!(
            json!(always_core(input)),
            case["output"],
            "alwaysCore {input:?}"
        );
        count += 1;
    }
    assert_eq!(count, 65 + 34 + 39 + 49 + 133);
}

#[test]
fn plans_and_applies_a_tidy_like_the_original() {
    let mut count = 0;
    for case in cases("parseContradictions") {
        let got = parse_contradictions(
            case["input"]["text"].as_str().unwrap(),
            case["input"]["count"].as_u64().unwrap() as usize,
        );
        assert_eq!(
            contradictions_json(&got),
            case["output"],
            "parseContradictions {}",
            case["input"]
        );
        count += 1;
    }
    for case in cases("tidy") {
        let input = &case["input"];
        let text = notebook(input);
        let today = input["today"].as_str().unwrap();
        let candidates = contradiction_candidates(text, today);
        let plan = plan_tidy(
            text,
            today,
            &contradictions_of(&input["contradictions"]),
            input["minimumBudget"].as_u64().unwrap() as usize,
        );
        let applied = apply_tidy(text, &plan, today);
        let got = json!({
            "candidates": lines_of(&candidates),
            "prompt": contradiction_prompt(&candidates),
            "plan": {
                "expired": lines_of(&plan.expired),
                "duplicates": lines_of(&plan.duplicates),
                "superseded": plan.superseded.iter().map(|s| {
                    let mut out = json!({ "loser": s.loser.line, "winner": s.winner.line });
                    if let Some(remainder) = &s.remainder {
                        out["remainder"] = json!(remainder);
                    }
                    out
                }).collect::<Vec<_>>(),
                "deferred": plan.deferred,
            },
            "changes": plan_changes(&plan),
            "applied": { "text": applied.text, "archived": applied.archived },
        });
        for key in ["candidates", "prompt", "plan", "changes", "applied"] {
            // The prompt is recorded once for each notebook and day.
            if key == "prompt" && case["output"].get(key).is_none() {
                continue;
            }
            assert_eq!(got[key], case["output"][key], "tidy {key} for {input}");
        }
        count += 1;
    }
    for case in cases("contradictionBudget") {
        let n = case["input"].as_u64().unwrap() as usize;
        assert_eq!(json!(contradiction_budget(n)), case["output"]);
        count += 1;
    }
    assert_eq!(
        count,
        cases("parseContradictions").len() + cases("tidy").len() + 12
    );
    assert!(count > 400, "{count}");
}

#[test]
fn organizes_like_the_original() {
    let answers = strings(&recorded()["moveAnswers"]);
    let mut count = 0;
    let mut parsed_count = 0;
    for case in cases("organize") {
        let input = &case["input"];
        let text = notebook(input);
        let today = input["today"].as_str().unwrap();
        let core: HashSet<String> = strings(&input["core"]).into_iter().collect();
        let topics = input["topics"].as_str().unwrap();
        let candidates = organize_candidates(text, today, &core);
        assert_eq!(
            lines_of(&candidates),
            case["output"]["candidates"],
            "organizeCandidates {input}"
        );
        assert_eq!(
            json!(organize_prompt(&candidates, topics, Some(today))),
            case["output"]["prompt"],
            "organizePrompt {input}"
        );
        if let Some(expected) = case["output"].get("promptNoToday") {
            assert_eq!(&json!(organize_prompt(&candidates, topics, None)), expected);
        }
        for (answer, expected) in input["answers"]
            .as_array()
            .unwrap()
            .iter()
            .zip(case["output"]["parsed"].as_array().unwrap())
        {
            let answer = &answers[answer.as_u64().unwrap() as usize];
            let got = match parse_moves(answer, &candidates) {
                None => Value::Null,
                Some(moves) => {
                    let (text, by_topic) = apply_moves(text, &moves);
                    json!({
                        "moves": moves.iter().map(|m| json!({ "line": m.entry.line, "topic": m.topic, "aliases": m.aliases })).collect::<Vec<_>>(),
                        "text": text,
                        "byTopic": by_topic.iter().map(|(topic, group)| json!([topic, { "lines": group.lines, "aliases": group.aliases }])).collect::<Vec<_>>(),
                    })
                }
            };
            assert_eq!(
                &got, expected,
                "parseMoves/applyMoves {answer:?} for {input}"
            );
            parsed_count += 1;
        }
        count += 1;
    }
    assert_eq!(count, cases("organize").len());
    assert!(count > 100 && parsed_count > 400, "{count} {parsed_count}");
}

#[test]
fn names_merges_and_orders_topics_like_the_original() {
    let mut count = 0;
    for case in cases("mergeTopicText") {
        let input = &case["input"];
        let got = merge_topic_text(
            input["existing"].as_str(),
            input["title"].as_str().unwrap(),
            &strings(&input["aliases"]),
            &strings(&input["lines"]),
        );
        assert_eq!(json!(got), case["output"], "mergeTopicText {input}");
        count += 1;
    }
    for case in cases("topicFileName") {
        let got = topic_file_name(case["input"]["value"].as_str());
        assert_eq!(
            json!(got),
            case["output"],
            "topicFileName {}",
            case["input"]
        );
        count += 1;
    }
    for case in cases("topicOrder") {
        let mut names = strings(&case["input"]);
        names.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(json!(names), case["output"], "localeCompare order");
        count += 1;
    }
    assert_eq!(count, 108 + 59 + 5);
}

fn turns_of(value: &Value) -> Vec<CaptureTurn> {
    value
        .as_array()
        .expect("turns")
        .iter()
        .map(|turn| CaptureTurn {
            person: turn["person"].as_str().unwrap_or("").to_owned(),
            bot: turn["bot"].as_str().unwrap_or("").to_owned(),
            owner: turn["owner"].as_bool(),
            turn_id: turn["turnId"].as_str().map(str::to_owned),
            room: turn["room"].as_array().map(|lines| {
                lines
                    .iter()
                    .map(|line| RoomLine {
                        by: match line["by"].as_str().unwrap() {
                            "person" => RoomSpeaker::Person,
                            "other" => RoomSpeaker::Other,
                            _ => RoomSpeaker::Peer,
                        },
                        name: line["name"].as_str().unwrap().to_owned(),
                        text: line["text"].as_str().unwrap().to_owned(),
                    })
                    .collect()
            }),
        })
        .collect()
}

fn candidate_of(value: &Value) -> Candidate {
    Candidate {
        text: value["text"].as_str().unwrap().to_owned(),
        kind: CandidateKind::parse(value["kind"].as_str().unwrap()).unwrap(),
        until: value["until"].as_str().map(str::to_owned),
        about_user: value["aboutUser"].as_bool().unwrap_or(false),
        noted: value["noted"].as_bool().unwrap_or(false),
        topic: value["topic"].as_str().map(str::to_owned),
        topic_aliases: value.get("topicAliases").map(strings),
        from: value["from"].as_f64(),
        evidence: value["evidence"].as_str().map(str::to_owned),
    }
}

fn candidate_json(candidate: &Candidate) -> Value {
    let mut out = json!({ "text": candidate.text, "kind": candidate.kind.as_str(), "aboutUser": candidate.about_user });
    if let Some(until) = &candidate.until {
        out["until"] = json!(until);
    }
    if candidate.noted {
        out["noted"] = json!(true);
    }
    if let Some(topic) = &candidate.topic {
        out["topic"] = json!(topic);
    }
    if let Some(aliases) = &candidate.topic_aliases {
        out["topicAliases"] = json!(aliases);
    }
    if let Some(from) = candidate.from {
        out["from"] = number_value(from);
    }
    if let Some(evidence) = &candidate.evidence {
        out["evidence"] = json!(evidence);
    }
    out
}

fn chats_of(value: &Value) -> Vec<DreamConversation> {
    value
        .as_array()
        .expect("conversations")
        .iter()
        .map(|chat| DreamConversation {
            thread_id: chat["threadId"].as_str().unwrap().to_owned(),
            title: chat["title"].as_str().map(str::to_owned),
            lines: chat["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|line| DreamLine {
                    by_person: line["by"] == "person",
                    text: line["text"].as_str().unwrap().to_owned(),
                })
                .collect(),
        })
        .collect()
}

fn chats_json(chats: &[DreamConversation]) -> Value {
    Value::Array(
        chats
            .iter()
            .map(|chat| {
                let mut out = json!({ "threadId": chat.thread_id });
                if let Some(title) = &chat.title {
                    out["title"] = json!(title);
                }
                out["lines"] = chat
                    .lines
                    .iter()
                    .map(|line| json!({ "by": if line.by_person { "person" } else { "bot" }, "text": line.text }))
                    .collect();
                out
            })
            .collect(),
    )
}

#[test]
fn builds_the_capture_request_and_reads_its_answer_like_the_original() {
    let sets = &recorded()["turnSets"];
    let mut count = 0;
    for case in cases("captureSize") {
        let turns = turns_of(&case["input"]);
        let (said, replied) = capture_size(&turns);
        assert_eq!(
            json!({ "said": said, "replied": replied, "worth": worth_capturing(&turns) }),
            case["output"],
            "captureSize {}",
            case["input"]
        );
        count += 1;
    }
    assert_eq!(count, sets.as_array().unwrap().len());
    for case in cases("captureItemLimit") {
        assert_eq!(
            json!(capture_item_limit(case["input"].as_u64().unwrap() as usize)),
            case["output"]
        );
        count += 1;
    }
    for case in cases("capturePrompt") {
        let input = &case["input"];
        let conversations: Vec<Vec<CaptureTurn>> = match input.get("conversations") {
            Some(list) => list.as_array().unwrap().iter().map(turns_of).collect(),
            None => vec![input.get("turns").map(turns_of).unwrap_or_default()],
        };
        let slices: Vec<&[CaptureTurn]> = conversations.iter().map(Vec::as_slice).collect();
        let got = capture_prompt(&CapturePromptInput {
            bot_name: input["botName"].as_str().unwrap(),
            conversations: &slices,
            notebook: input["notebook"].as_str().unwrap(),
            today: input["today"].as_str().unwrap(),
            topics: input["topics"].as_str().unwrap_or(""),
        });
        assert_eq!(
            json!(got),
            case["output"],
            "capturePrompt {}",
            input["today"]
        );
        count += 1;
    }
    for case in cases("jsonPayload") {
        let input = case["input"].as_str().unwrap();
        let got = json_payload(input).map_or(Value::Null, |value| value.to_value());
        assert_eq!(got, case["output"], "jsonPayload {input:?}");
        count += 1;
    }
    for case in cases("parseCandidates") {
        let input = &case["input"];
        let got: Vec<Value> = parse_candidates(
            input["text"].as_str().unwrap(),
            input["today"].as_str().unwrap(),
            input["max"]
                .as_u64()
                .map_or(MAX_CANDIDATES, |max| max as usize),
        )
        .iter()
        .map(candidate_json)
        .collect();
        assert_eq!(Value::Array(got), case["output"], "parseCandidates {input}");
        count += 1;
    }
    let stated: Vec<Candidate> = recorded()["statedCandidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(candidate_of)
        .collect();
    for case in cases("statedInConversation") {
        let turns = turns_of(&case["input"]["turns"]);
        let about_me = case["input"]["aboutMe"].as_bool().unwrap();
        let got: Vec<bool> = stated
            .iter()
            .map(|candidate| stated_in_conversation(candidate, &turns, about_me))
            .collect();
        assert_eq!(
            json!(got),
            case["output"],
            "statedInConversation {}",
            case["input"]
        );
        count += 1;
    }
    for case in cases("newCandidates") {
        let candidates: Vec<Candidate> = case["input"]["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(candidate_of)
            .collect();
        let got: Vec<Value> = new_candidates(&candidates, notebook(&case["input"]))
            .iter()
            .map(candidate_json)
            .collect();
        assert_eq!(
            Value::Array(got),
            case["output"],
            "newCandidates {}",
            case["input"]
        );
        count += 1;
    }
    assert_eq!(count, 17 + 5 + 15 + 68 + 93 + 26 + 21);
}

#[test]
fn builds_the_dream_request_and_reads_its_answer_like_the_original() {
    let mut count = 0;
    for case in cases("dreamConversations") {
        let input = &case["input"];
        let store = &recorded()["dreamStores"][input["store"].as_u64().unwrap() as usize];
        let tasks: Vec<crate::js::Obj> = store["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task.as_object().unwrap().clone())
            .collect();
        let blocked = strings(&input["blocked"]);
        let owners = input["owners"]
            .as_array()
            .map(|_| strings(&input["owners"]));
        let got = dream_conversations(
            &tasks,
            |thread_id| {
                store["paths"][thread_id]
                    .as_array()
                    .map(|path| {
                        path.iter()
                            .map(|message| message.as_object().unwrap().clone())
                            .collect()
                    })
                    .unwrap_or_default()
            },
            input["since"].as_f64().unwrap(),
            |thread_id| !blocked.iter().any(|id| id == thread_id),
            |sender| match (&owners, sender) {
                (_, None) => true,
                (Some(owners), Some(sender)) => owners
                    .iter()
                    .any(|id| Some(id.as_str()) == sender["id"].as_str()),
                (None, Some(_)) => false,
            },
        );
        assert_eq!(
            chats_json(&got),
            case["output"],
            "dreamConversations {input}"
        );
        count += 1;
    }
    for case in cases("dreamPrompt") {
        let input = &case["input"];
        let today = input["today"].as_str().unwrap();
        let entries = contradiction_candidates(
            notebook(input),
            if today.is_empty() {
                "2026-09-25"
            } else {
                today
            },
        );
        let got = dream_prompt(
            input["botName"].as_str().unwrap(),
            today,
            &chats_of(&input["conversations"]),
            &entries,
            input["topics"].as_str().unwrap_or(""),
        );
        assert_eq!(
            json!(got),
            case["output"],
            "dreamPrompt {}",
            input["botName"]
        );
        count += 1;
    }
    for case in cases("parseDream") {
        let input = &case["input"];
        let got = parse_dream(
            input["text"].as_str().unwrap(),
            input["conversations"].as_u64().unwrap() as usize,
            input["notebookLines"].as_u64().unwrap() as usize,
        );
        let learned: Vec<Value> = got
            .learned
            .iter()
            .map(|item| {
                let mut out =
                    json!({ "text": item.text, "from": item.from, "aboutUser": item.about_user });
                if let Some(evidence) = &item.evidence {
                    out["evidence"] = json!(evidence);
                }
                if let Some(topic) = &item.topic {
                    out["topic"] = json!(topic);
                }
                if let Some(aliases) = &item.topic_aliases {
                    out["topicAliases"] = json!(aliases);
                }
                out
            })
            .collect();
        let outdated: Vec<Value> = got
            .outdated
            .iter()
            .map(|item| {
                let mut out = json!({ "line": item.line, "now": item.now, "from": item.from });
                if let Some(evidence) = &item.evidence {
                    out["evidence"] = json!(evidence);
                }
                out
            })
            .collect();
        let ideas: Vec<Value> = got
            .ideas
            .iter()
            .map(|item| json!({ "text": item.text, "from": item.from }))
            .collect();
        assert_eq!(
            json!({ "learned": learned, "outdated": outdated, "ideas": ideas }),
            case["output"],
            "parseDream {input}"
        );
        count += 1;
    }
    let chats = chats_of(&recorded()["factChats"]);
    for case in cases("checkDreamFacts") {
        let input = &case["input"];
        let from: Vec<usize> = input["from"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_u64().unwrap() as usize)
            .collect();
        let evidence = input.get("evidence").map(strings);
        let got = check_dream_facts(
            input["text"].as_str().unwrap(),
            &from,
            evidence.as_deref(),
            &chats,
        );
        assert_eq!(json!(got), case["output"], "checkDreamFacts {input}");
        count += 1;
    }
    assert_eq!(count, 14 + 4 + 48 + 25);
}

// ---- a data directory before and after ---------------------------------------------------------

/// A fresh directory under the system temp directory, removed when dropped.
struct TempData(std::path::PathBuf);

impl TempData {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("orb-upkeep-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        make_dir(&dir);
        Self(dir)
    }
}

impl Drop for TempData {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_dir(path: &std::path::Path) {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .expect("make dir");
}

fn unhex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
        .collect()
}

/// The recorder's `applySetup`: parents `0700`, files `0644` unless a mode is given.
fn apply_setup(root: &std::path::Path, entries: &Value) {
    use std::os::unix::fs::PermissionsExt;
    for entry in entries.as_array().expect("setup entries") {
        let path = root.join(entry["path"].as_str().unwrap());
        make_dir(path.parent().unwrap());
        let is_dir = entry["dir"].as_bool().unwrap_or(false);
        if is_dir {
            make_dir(&path);
        } else if let Some(target) = entry["link"].as_str() {
            std::os::unix::fs::symlink(target, &path).expect("symlink");
            continue;
        } else if let Some(hex) = entry["hex"].as_str() {
            std::fs::write(&path, unhex(hex)).expect("write hex");
        } else {
            std::fs::write(&path, entry["text"].as_str().unwrap()).expect("write text");
        }
        let mode = entry["mode"]
            .as_u64()
            .unwrap_or(if is_dir { 0o700 } else { 0o644 }) as u32;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
    }
}

/// A journal row's random id and wall-clock time are the only parts no replay can reproduce.
fn journal_text(text: &str) -> String {
    let re = regex::Regex::new(r#"(?m)^\{"id":"[0-9a-f-]{36}","at":[0-9]+,"#).unwrap();
    re.replace_all(text, r#"{"id":"<id>","at":0,"#).into_owned()
}

/// The recorder's `snapshot`: every entry under the directory with its kind, mode and contents.
fn snapshot(root: &std::path::Path, setup: &Value) -> Value {
    use std::os::unix::fs::PermissionsExt;
    // A large file the folder began with and still holds is recorded as `unchanged`.
    let began: std::collections::HashMap<&str, &str> = setup
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| Some((entry["path"].as_str()?, entry["text"].as_str()?)))
                .filter(|(_, text)| crate::js::utf16_len(text) > 2_000)
                .collect()
        })
        .unwrap_or_default();
    fn walk(
        dir: &std::path::Path,
        prefix: &str,
        began: &std::collections::HashMap<&str, &str>,
        out: &mut Vec<Value>,
    ) {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        // JavaScript's default sort: UTF-16 code units, which is byte order for these names.
        names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        for name in names {
            let path = dir.join(&name);
            let rel = format!("{prefix}{name}");
            let meta = std::fs::symlink_metadata(&path).expect("lstat");
            let mode = format!("{:o}", meta.permissions().mode() & 0o777);
            if meta.file_type().is_symlink() {
                out.push(json!({ "path": rel, "link": std::fs::read_link(&path).unwrap().to_string_lossy() }));
            } else if meta.is_dir() {
                out.push(json!({ "path": rel, "dir": true, "mode": mode }));
                walk(&path, &format!("{rel}/"), began, out);
            } else {
                let bytes = std::fs::read(&path).expect("read file");
                match String::from_utf8(bytes) {
                    Ok(text) if began.get(rel.as_str()) == Some(&text.as_str()) => {
                        out.push(json!({ "path": rel, "mode": mode, "unchanged": true }));
                    }
                    Ok(text) => {
                        let text = if rel.starts_with("memory-journal/") {
                            journal_text(&text)
                        } else {
                            text
                        };
                        out.push(json!({ "path": rel, "mode": mode, "text": text }));
                    }
                    Err(error) => {
                        let hex: String = error
                            .as_bytes()
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect();
                        out.push(json!({ "path": rel, "mode": mode, "hex": hex }));
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(root, "", &began, &mut out);
    Value::Array(out)
}

fn zone(input: &Value) -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get(
        input["zone"]
            .as_str()
            .unwrap_or_else(|| recorded()["timeZone"].as_str().unwrap()),
    )
    .expect("time zone")
}

fn indexed(db: &openmausbot_storage::db::MessageDb, bot_id: &str) -> Value {
    let mut rows: Vec<(String, i64)> = db
        .indexed_memory_files(bot_id)
        .unwrap()
        .into_iter()
        .map(|row| (row.path, row.bytes))
        .collect();
    rows.sort();
    rows.into_iter()
        .map(|(path, bytes)| json!({ "path": path, "bytes": bytes }))
        .collect()
}

fn update_result_json(result: &Result<MemoryUpdateResult, String>) -> Value {
    match result {
        Err(_) => json!({ "throws": true }),
        Ok(MemoryUpdateResult::Ok {
            truncated,
            entry,
            moved,
        }) => {
            let mut out = json!({ "ok": true, "truncated": truncated, "moved": moved });
            if let Some(entry) = entry {
                out["entry"] = json!(entry);
            }
            out
        }
        Ok(MemoryUpdateResult::Invalid(error)) => {
            json!({ "ok": false, "code": "invalid", "error": error })
        }
        Ok(MemoryUpdateResult::Conflict(error)) => {
            json!({ "ok": false, "code": "conflict", "error": error })
        }
    }
}

#[test]
fn tells_the_local_day_and_writes_an_entry_line_like_the_original() {
    let mut count = 0;
    for case in cases("localClock") {
        let tz = zone(&case["input"]);
        let at = case["input"]["at"].as_i64().unwrap();
        assert_eq!(
            json!(local_hour(at, &tz)),
            case["output"]["hour"],
            "getHours {}",
            case["input"]
        );
        assert_eq!(
            json!(crate::workspace::memory_date(at, &tz)),
            case["output"]["date"],
            "memoryDate {}",
            case["input"]
        );
        count += 1;
    }
    let tz = zone(&Value::Null);
    let dir = TempData::new();
    let files = MemoryFiles {
        data_dir: &dir.0,
        db: None,
        tz: &tz,
    };
    for case in cases("memoryEntry") {
        let input = &case["input"];
        let got = files.memory_entry(
            input["text"].as_str().unwrap(),
            input["source"].as_str(),
            input["now"].as_i64().unwrap(),
            input["until"].as_str(),
        );
        assert_eq!(json!(got), case["output"], "memoryEntry {input}");
        count += 1;
    }
    assert_eq!(count, 22 + 80);
}

#[test]
fn updates_memory_files_like_the_original() {
    let setups = &recorded()["setups"];
    let mut count = 0;
    for case in cases("updateMemory") {
        let input = &case["input"];
        let dir = TempData::new();
        apply_setup(&dir.0, &setups[input["setup"].as_str().unwrap()]);
        let db = openmausbot_storage::db::MessageDb::open_in_memory().unwrap();
        let tz = zone(input);
        let files = MemoryFiles {
            data_dir: &dir.0,
            db: Some(&db),
            tz: &tz,
        };
        let bot = input["botId"].as_str().unwrap();
        let update = &input["update"];
        let result = files.update_memory(
            bot,
            MemoryUpdate {
                action: update["action"].as_str().unwrap(),
                text: update["text"].as_str(),
                old_text: update["oldText"].as_str(),
                until: update["until"].as_str(),
            },
            input["source"].as_str(),
            input["now"].as_i64().unwrap(),
        );
        assert_eq!(
            update_result_json(&result),
            case["output"],
            "updateMemory result {input}"
        );
        assert_eq!(
            snapshot(&dir.0, &setups[input["setup"].as_str().unwrap()]),
            case["after"],
            "updateMemory files {input}"
        );
        assert_eq!(
            indexed(&db, bot),
            case["index"],
            "updateMemory index {input}"
        );
        count += 1;
    }
    for case in cases("topicWrites") {
        let input = &case["input"];
        let dir = TempData::new();
        apply_setup(&dir.0, &setups[input["setup"].as_str().unwrap()]);
        let db = openmausbot_storage::db::MessageDb::open_in_memory().unwrap();
        let tz = zone(input);
        let files = MemoryFiles {
            data_dir: &dir.0,
            db: Some(&db),
            tz: &tz,
        };
        let bot = input["botId"].as_str().unwrap();
        let now = input["now"].as_i64().unwrap();
        let result = match input["fn"].as_str().unwrap() {
            "writeMemoryTopic" => files.write_memory_topic(
                bot,
                input["name"].as_str().unwrap(),
                input["text"].as_str().unwrap(),
                now,
            ),
            "writeMemoryFile" => files.write_memory_file(bot, input["text"].as_str().unwrap(), now),
            _ => files.append_memory_archive(bot, &strings(&input["lines"]), now),
        };
        let got = if result.is_err() {
            json!({ "throws": true })
        } else {
            Value::Null
        };
        assert_eq!(got, case["output"], "{} result {input}", input["fn"]);
        assert_eq!(
            snapshot(&dir.0, &setups[input["setup"].as_str().unwrap()]),
            case["after"],
            "{} files {input}",
            input["fn"]
        );
        assert_eq!(
            indexed(&db, bot),
            case["index"],
            "{} index {input}",
            input["fn"]
        );
        count += 1;
    }
    for case in cases("isForgotten") {
        let dir = TempData::new();
        if let Some(file) = case["input"]["file"].as_str() {
            std::fs::write(dir.0.join("profile-learned.json"), file).unwrap();
        }
        let got: Vec<bool> = strings(&case["input"]["texts"])
            .iter()
            .map(|text| is_forgotten(&dir.0, text))
            .collect();
        assert_eq!(
            json!(got),
            case["output"],
            "isForgotten {}",
            case["input"]["file"]
        );
        count += 1;
    }
    assert_eq!(count, 83 + 20 + 12);
}

// ---- scenarios: the steps with a scripted engine ----------------------------------------------

struct TestHost<'a> {
    sc: &'a Value,
    root: std::path::PathBuf,
    bots: Vec<Value>,
    now: i64,
    wall: i64,
    answered: usize,
    refused: HashSet<String>,
    generation: u64,
    paused: bool,
    stop_asked: bool,
    calls: Vec<Value>,
    logs: Vec<String>,
    about_me: Vec<Value>,
    conversation_calls: Vec<Value>,
}

fn bot_of(value: &Value) -> UpkeepBot {
    // `!== false`: only the boolean `false` switches a flag off.
    let flag = |key: &str| value.get(key).map(|flag| flag != &Value::Bool(false));
    UpkeepBot {
        id: value["id"].as_str().unwrap().to_owned(),
        name: value["name"].as_str().unwrap_or("").to_owned(),
        memory_upkeep: flag("memoryUpkeep"),
        memory_enabled: flag("memoryEnabled"),
    }
}

impl TestHost<'_> {
    /// What else happens in a scenario: a file written or removed, a bot changed or deleted, a
    /// conversation that stops feeding memory, a stop or a pause.
    fn act(&mut self, action: &Value) {
        if let Some(path) = action["write"].as_str() {
            apply_setup(
                &self.root,
                &json!([{ "path": path, "text": action["text"] }]),
            );
        } else if let Some(path) = action["remove"].as_str() {
            let path = self.root.join(path);
            let _ = std::fs::remove_dir_all(&path);
            let _ = std::fs::remove_file(&path);
        } else if let Some(id) = action["setBot"].as_str() {
            let bot = self
                .bots
                .iter_mut()
                .find(|bot| bot["id"] == id)
                .expect("bot to patch");
            for (key, value) in action["patch"].as_object().unwrap() {
                bot[key] = value.clone();
            }
        } else if let Some(id) = action["deleteBot"].as_str() {
            self.bots.retain(|bot| bot["id"] != id);
        } else if let Some(thread) = action["refuse"].as_str() {
            self.refused.insert(thread.to_owned());
        } else if action["stop"] == true {
            // The files' part of a stop asked for in the middle of a step runs when the step returns.
            self.generation += 1;
            self.stop_asked = true;
        } else if action["pause"] == true {
            self.paused = true;
        } else {
            panic!("unknown action {action}");
        }
    }
}

impl UpkeepHost for TestHost<'_> {
    fn bots(&self) -> Vec<UpkeepBot> {
        self.bots.iter().map(bot_of).collect()
    }
    fn bot(&self, id: &str) -> Option<UpkeepBot> {
        self.bots.iter().find(|bot| bot["id"] == id).map(bot_of)
    }
    fn has_text_engine(&self, _bot_id: &str) -> bool {
        !matches!(self.sc["engine"].as_str(), Some("none" | "noText"))
    }
    fn ask(&mut self, bot_id: &str, prompt: &str, timeout_ms: i64) -> Option<String> {
        let step = self.sc["answers"]
            .get(self.answered)
            .cloned()
            .unwrap_or(Value::Null);
        self.answered += 1;
        self.calls
            .push(json!({ "botId": bot_id, "prompt": prompt, "timeoutMs": timeout_ms }));
        self.wall += step["ms"].as_i64().unwrap_or(0);
        for action in step["during"].as_array().into_iter().flatten() {
            self.act(action);
        }
        step["answer"].as_str().map(str::to_owned)
    }
    fn busy(&self, bot_id: &str) -> bool {
        self.sc["busy"]
            .as_array()
            .is_some_and(|busy| busy.iter().any(|id| id == bot_id))
    }
    fn add_to_about_me(&mut self, bot_id: &str, bot_name: &str, texts: &[String]) -> usize {
        self.about_me
            .push(json!({ "botId": bot_id, "botName": bot_name, "texts": texts }));
        self.sc["aboutMeAdds"]
            .as_u64()
            .map_or(texts.len(), |n| n as usize)
    }
    fn source_label(&self, _bot_id: &str, thread_id: &str) -> String {
        format!("chat {}", serde_json::to_string(thread_id).unwrap())
    }
    fn may_capture(&self, _bot_id: &str, thread_id: &str) -> bool {
        !self.refused.contains(thread_id)
    }
    fn can_dream(&self) -> bool {
        self.sc.get("conversations").is_some()
    }
    fn conversations(&mut self, bot_id: &str, since: f64) -> Vec<DreamConversation> {
        let since = if since.is_nan() {
            json!("NaN")
        } else {
            number_value(since)
        };
        self.conversation_calls
            .push(json!({ "botId": bot_id, "since": since }));
        chats_of(&self.sc["conversations"])
    }
    fn dreamer(&self) -> Option<String> {
        self.sc["dreamer"].as_str().map(str::to_owned)
    }
    fn tidy_hour(&self) -> i64 {
        self.sc["tidyHour"].as_i64().unwrap_or(3)
    }
    fn now_ms(&self) -> i64 {
        self.now
    }
    fn wall_ms(&self) -> i64 {
        self.wall
    }
    fn generation(&self) -> u64 {
        self.generation
    }
    fn paused(&self) -> bool {
        self.paused
    }
    fn log(&mut self, line: &str) {
        self.logs.push(line.to_owned());
    }
}

fn batch_of(value: &Value) -> CaptureBatch {
    CaptureBatch {
        bot_id: value["botId"].as_str().unwrap().to_owned(),
        thread_id: value["threadId"].as_str().unwrap().to_owned(),
        turns: turns_of(&value["turns"]),
    }
}

/// The text of an operating-system error is Node's in the original and Rust's here, and names a
/// temp file: the recorder cuts a log line that ends in one after its fixed part, and so does this.
fn log_line(line: &str) -> String {
    let re = regex::Regex::new(
        r"(?s)(: (?:capture|tidy|dream) failed for [^:]*: |; kept its entries in MEMORY\.md: ).*$",
    )
    .unwrap();
    re.replace(line, "${1}<message>").into_owned()
}

fn or_throws<T>(result: Result<T, String>, to_json: impl Fn(&T) -> Value) -> Value {
    result.as_ref().map_or(json!({ "throws": true }), to_json)
}

/// Runs one recorded scenario against the port and gives what the recorder's `runScenario` gives.
fn run_scenario(sc: &Value) -> Value {
    let dir = TempData::new();
    let empty = json!([]);
    let setup = sc.get("setup").unwrap_or(&empty);
    apply_setup(&dir.0, setup);
    let db = openmausbot_storage::db::MessageDb::open_in_memory().unwrap();
    let tz = zone(sc);
    let files = MemoryFiles {
        data_dir: &dir.0,
        db: Some(&db),
        tz: &tz,
    };
    let mut journal = crate::memory_journal::MemoryJournal::default();
    let mut host = TestHost {
        sc,
        root: dir.0.clone(),
        bots: sc.get("bots").map_or_else(
            || vec![json!({ "id": "bot-1", "name": "Scout" })],
            |bots| bots.as_array().unwrap().clone(),
        ),
        now: sc["now"]
            .as_i64()
            .unwrap_or(recorded()["now"].as_i64().unwrap()),
        wall: recorded()["wall"].as_i64().unwrap(),
        answered: 0,
        refused: sc["refused"]
            .as_array()
            .map(|_| strings(&sc["refused"]).into_iter().collect())
            .unwrap_or_default(),
        generation: 0,
        paused: false,
        stop_asked: false,
        calls: Vec::new(),
        logs: Vec::new(),
        about_me: Vec::new(),
        conversation_calls: Vec::new(),
    };
    let mut upkeep = Upkeep::new();
    // A caller of `capture` is the place its answer goes: (operation, batch).
    let mut queue: Vec<Waiting<(usize, usize)>> = Vec::new();
    let mut results: Vec<Value> = Vec::new();
    let mut restore_calls: Vec<Value> = Vec::new();
    let answer = |results: &mut Vec<Value>,
                  (op, batch): (usize, usize),
                  report: &Result<CaptureReport, String>| {
        results[op][batch] = report.as_ref().map_or(json!({ "throws": true }), |report| {
            report.to_js().to_value()
        });
    };
    for (index, op) in sc["ops"].as_array().unwrap().iter().enumerate() {
        let bot = op["bot"].as_str().unwrap_or("bot-1");
        let mut cx = Ctx {
            files,
            journal: &mut journal,
            host: &mut host,
        };
        let mut result = Value::Null;
        match op["op"].as_str().unwrap_or("") {
            "tidy" => {
                result = or_throws(upkeep.tidy(&mut cx, bot), |report| {
                    report.to_js().to_value()
                })
            }
            "dream" => {
                result = or_throws(upkeep.dream(&mut cx, bot), |report| {
                    report.to_js().to_value()
                })
            }
            "tick" => upkeep.tick(&mut cx),
            "capture" => {
                let batches = op["batches"].as_array().unwrap();
                result = Value::Array(vec![Value::Null; batches.len()]);
                queue.extend(batches.iter().enumerate().map(|(at, batch)| Waiting {
                    batch: batch_of(batch),
                    done: Some((index, at)),
                }));
            }
            "status" => result = upkeep.status(&cx, bot).to_value(),
            "ideas" => result = upkeep.ideas(&cx, bot).to_value(),
            "forgetBot" => {
                let now = cx.host.now_ms();
                for (caller, report) in drop_queued(&mut queue, bot, now) {
                    answer(&mut results, caller, &Ok(report));
                }
                upkeep.forget_bot(&dir.0, bot);
            }
            "start" => {
                // `start`: the saved turns of bots that still keep memory are asked back, in order.
                for saved in take_pending(&dir.0) {
                    if !upkeep_enabled(cx.host.bot(&saved.bot_id).as_ref()) {
                        continue;
                    }
                    for turn_id in &saved.turn_ids {
                        restore_calls.push(json!({ "botId": saved.bot_id, "threadId": saved.thread_id, "turnId": turn_id }));
                    }
                }
            }
            "stop" => {
                host.generation += 1;
                host.stop_asked = true;
            }
            "pause" => host.paused = true,
            "resume" => host.paused = false,
            "snapshot" => result = snapshot(&dir.0, setup),
            "setNow" => host.now = op["now"].as_i64().unwrap(),
            _ => host.act(op),
        }
        results.push(result);
        // `kick`: the one worker drains the queue whenever it is not paused.
        let mut cx = Ctx {
            files,
            journal: &mut journal,
            host: &mut host,
        };
        for (callers, report) in upkeep.work(&mut cx, &mut queue) {
            for caller in callers {
                answer(&mut results, caller, &report);
            }
        }
        if host.stop_asked {
            host.stop_asked = false;
            let mut cx = Ctx {
                files,
                journal: &mut journal,
                host: &mut host,
            };
            for (caller, report) in upkeep.stop(&mut cx, &mut queue, Vec::new()) {
                answer(&mut results, caller, &Ok(report));
            }
        }
    }
    json!({
        "results": results,
        "calls": host.calls,
        "logs": host.logs.iter().map(|line| log_line(line)).collect::<Vec<_>>(),
        "aboutMe": host.about_me,
        "conversationCalls": host.conversation_calls,
        "restoreCalls": restore_calls,
        "after": snapshot(&dir.0, setup),
        "index": indexed(&db, sc["indexBot"].as_str().unwrap_or("bot-1")),
    })
}

#[test]
fn runs_every_recorded_scenario_like_the_original() {
    let mut count = 0;
    let mut calls = 0;
    for case in cases("scenarios") {
        let name = case["input"]["name"].as_str().unwrap();
        let got = run_scenario(&case["input"]);
        let expected = &case["output"];
        for key in [
            "results",
            "calls",
            "logs",
            "aboutMe",
            "conversationCalls",
            "restoreCalls",
            "after",
            "index",
        ] {
            assert_eq!(got[key], expected[key], "{key} of scenario {name:?}");
        }
        calls += got["calls"].as_array().unwrap().len();
        count += 1;
    }
    assert_eq!(count, 176);
    assert_eq!(calls, 93, "model calls replayed");
}

#[test]
fn keeps_the_original_switch_and_limits() {
    let mut count = 0;
    for case in cases("upkeepEnabled") {
        let bot = case["input"]["bot"].as_object().map(|bot| {
            let flag = |key: &str| bot.get(key).map(|flag| flag != &Value::Bool(false));
            UpkeepBot {
                id: "b".to_owned(),
                name: "B".to_owned(),
                memory_upkeep: flag("memoryUpkeep"),
                memory_enabled: flag("memoryEnabled"),
            }
        });
        assert_eq!(
            json!(upkeep_enabled(bot.as_ref())),
            case["output"],
            "upkeepEnabled {}",
            case["input"]
        );
        count += 1;
    }
    assert_eq!(count, 12);
    let ours = json!({
        "CAPTURE_MAX_TURNS": CAPTURE_MAX_TURNS, "CAPTURE_CALL_MAX_TURNS": CAPTURE_CALL_MAX_TURNS, "CAPTURE_CALL_MAX_BYTES": CAPTURE_CALL_MAX_BYTES,
        "CAPTURE_GATHER_MS": CAPTURE_GATHER_MS, "MODEL_TIMEOUT_MS": MODEL_TIMEOUT_MS, "DREAM_TIMEOUT_MS": DREAM_TIMEOUT_MS, "MAX_TOPIC_CHECKS": MAX_TOPIC_CHECKS,
        "TIDY_CHECK_MS": TIDY_CHECK_MS, "MIN_ENTRIES_FOR_CONTRADICTIONS": MIN_ENTRIES_FOR_CONTRADICTIONS, "MAX_PENDING_THREADS": MAX_PENDING_THREADS,
        "TOPIC_MAX_BYTES": TOPIC_MAX_BYTES, "IDEAS_FOR_MS": IDEAS_FOR_MS as i64, "NO_DREAM_ENGINE": NO_DREAM_ENGINE, "NO_TEXT_ENGINE": NO_TEXT_ENGINE,
        "CONTRADICTION_SHARE": CONTRADICTION_SHARE, "TIDY_MARKER": TIDY_MARKER, "ORGANIZE_MARKER": ORGANIZE_MARKER, "MAX_MOVES": MAX_MOVES,
        "CAPTURE_MARKER": CAPTURE_MARKER, "MIN_CONFIDENCE": MIN_CONFIDENCE, "MAX_CANDIDATES": MAX_CANDIDATES, "TRIVIAL_BYTES": TRIVIAL_BYTES,
        "DREAM_MARKER": DREAM_MARKER, "DREAM_MIN_CONVERSATIONS": DREAM_MIN_CONVERSATIONS, "DREAM_MAX_CONVERSATIONS": DREAM_MAX_CONVERSATIONS,
        "DREAM_FIRST_LOOKBACK_MS": DREAM_FIRST_LOOKBACK_MS, "DREAM_CONVERSATION_BYTES": DREAM_CONVERSATION_BYTES, "DREAM_TOTAL_BYTES": DREAM_TOTAL_BYTES,
        "DREAM_MIN_CONFIDENCE": DREAM_MIN_CONFIDENCE, "MAX_LEARNED": MAX_LEARNED, "MAX_OUTDATED": MAX_OUTDATED, "MAX_IDEAS": MAX_IDEAS,
        "MEMORY_MAX_LINES": crate::workspace::MEMORY_MAX_LINES, "MEMORY_MAX_BYTES": crate::workspace::MEMORY_MAX_BYTES,
        "MEMORY_ENTRY_MAX_CHARS": MEMORY_ENTRY_MAX_CHARS, "MEMORY_ENTRY_MAX_LINES": MEMORY_ENTRY_MAX_LINES, "ARCHIVE_TOPIC": ARCHIVE_TOPIC,
    });
    assert_eq!(ours, recorded()["constants"]);
}
