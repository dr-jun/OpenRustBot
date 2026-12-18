//! The manager against what the original's `server/webhooks.ts` answers.
//!
//! `tests/data/webhooks-cases.json` is written by `scripts/record-webhooks.mjs`: for each case, the
//! files a folder starts with, the calls made in order, and what each returned or threw, emitted
//! and posted, then the `webhooks.json` and `webhook-key` left behind. Both sides have their random
//! values (ids, endpoint ids, secrets, secret hashes, seals) numbered in the order they first
//! appear, so a case passes only when the same value stands in the same places.

use std::collections::{BTreeMap, HashMap, HashSet};

use regex::Regex;
use serde_json::{Value, json};

use super::*;

const ROOM_GONE: &str = "The room this webhook posts to no longer exists. Point the webhook at another room, or delete it.";

/// The server the recorder gave the original's manager.
struct TestHost {
    clock: i64,
    bots: BTreeMap<String, String>,
    emits: Vec<Value>,
    posts: Vec<Value>,
    threads: HashSet<String>,
    thread_count: usize,
}

impl Host for TestHost {
    fn now(&self) -> i64 {
        self.clock
    }

    fn bot_state(&self, bot_id: &str) -> BotState {
        match self.bots.get(bot_id).map(String::as_str) {
            Some(state) if state != "missing" => BotState::Present,
            _ => BotState::Missing,
        }
    }

    fn room_member(&self, bot_id: &str, _group_id: &str) -> Result<(), Refusal> {
        Err(match self.bot_state(bot_id) {
            BotState::Present => Refusal::Status(404, ROOM_GONE.to_owned()),
            BotState::Missing => {
                Refusal::Status(404, "The assigned MAUS no longer exists".to_owned())
            }
        })
    }

    fn emit(&mut self, frame: Value) {
        self.emits.push(frame);
    }

    fn routine_runs_kept(&self) -> bool {
        false
    }

    fn post_thread(&mut self, trigger: &Obj) -> Result<Option<String>, String> {
        if let Some(thread) = get_str(trigger, "resultsThreadId")
            && self.threads.contains(thread)
        {
            return Ok(Some(thread.to_owned()));
        }
        self.thread_count += 1;
        let thread = format!("thread-{}", self.thread_count);
        self.threads.insert(thread.clone());
        Ok(Some(thread))
    }

    fn post(&mut self, bot_id: &str, thread_id: &str, text: &str) -> Result<(), String> {
        self.posts
            .push(json!({ "botId": bot_id, "threadId": thread_id, "text": text }));
        Ok(())
    }
}

/// Numbers every random value in the order it first appears.
struct Tokens {
    pattern: Regex,
    sealed: Regex,
    seen: HashMap<String, usize>,
}

impl Tokens {
    fn new() -> Self {
        Self {
            pattern: Regex::new(
                r"whsec_[A-Za-z0-9_-]{43}|wh_[A-Za-z0-9_-]{16}|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[0-9a-f]{64}",
            )
            .unwrap(),
            sealed: Regex::new(r#""sealedSecret": "([A-Za-z0-9+/=]*)""#).unwrap(),
            seen: HashMap::new(),
        }
    }

    fn token(&mut self, raw: &str) -> String {
        let next = self.seen.len() + 1;
        let number = *self.seen.entry(raw.to_owned()).or_insert(next);
        format!("<{number}>")
    }

    fn text(&mut self, text: &str) -> String {
        let pattern = self.pattern.clone();
        pattern
            .replace_all(text, |caps: &regex::Captures<'_>| self.token(&caps[0]))
            .into_owned()
    }

    fn value(&mut self, value: &Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.text(text)),
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| self.value(item)).collect())
            }
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, value)| (self.text(key), self.value(value)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    /// A saved file: its seals first, then everything else.
    fn file(&mut self, text: &str) -> String {
        let sealed = self.sealed.clone();
        let text = sealed
            .replace_all(text, |caps: &regex::Captures<'_>| {
                format!("\"sealedSecret\": \"{}\"", self.token(&caps[1]))
            })
            .into_owned();
        self.text(&text)
    }
}

fn event(value: &Value) -> WebhookEvent {
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    WebhookEvent {
        payload: value.get("payload").cloned(),
        content_type: text("contentType"),
        event_name: text("eventName"),
        user_agent: text("userAgent"),
        delivery_id: text("deliveryId"),
    }
}

fn credential_pair(webhook: Obj, secret: Option<String>) -> Value {
    json!({ "webhook": Value::Object(webhook), "secret": secret })
}

struct Made {
    id: String,
    endpoint: String,
    secret: String,
}

fn resolve(value: &Value, made: &[Made]) -> Value {
    match value {
        Value::String(text) => {
            let found = text.strip_prefix('$').and_then(|rest| {
                let (kind, at) = rest.split_once(':')?;
                let entry = made.get(at.parse::<usize>().ok()?)?;
                Some(match kind {
                    "id" => entry.id.clone(),
                    "endpoint" => entry.endpoint.clone(),
                    "secret" => entry.secret.clone(),
                    _ => return None,
                })
            });
            Value::String(found.unwrap_or_else(|| text.clone()))
        }
        Value::Array(items) => Value::Array(items.iter().map(|item| resolve(item, made)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), resolve(value, made)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn text_of(op: &Value, key: &str) -> String {
    op.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Runs one recorded case against the port: what each call came to, and the files left.
fn replay(case: &Value) -> (Vec<Value>, Option<String>, Option<String>) {
    let dir = std::env::temp_dir().join(format!("orb-webhooks-case-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    for (path, text) in case["files"].as_object().unwrap() {
        std::fs::write(dir.join(path), text.as_str().unwrap()).unwrap();
    }
    let start = case["start"].as_i64().unwrap();
    let mut host = TestHost {
        clock: start,
        bots: case["bots"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(id, state)| (id.clone(), state.as_str().unwrap().to_owned()))
            .collect(),
        emits: Vec::new(),
        posts: Vec::new(),
        threads: HashSet::new(),
        thread_count: 0,
    };
    let mut manager = WebhookManager::open(&dir, start);
    let mut made: Vec<Made> = Vec::new();
    let mut results = Vec::new();
    for raw in case["ops"].as_array().unwrap() {
        let op = resolve(raw, &made);
        let (emits, posts) = (host.emits.len(), host.posts.len());
        let outcome: Result<Value, Refusal> = match op["op"].as_str().unwrap() {
            "tick" => {
                host.clock += op["ms"].as_i64().unwrap();
                Ok(Value::Null)
            }
            "create" => manager
                .create(&op["input"], &mut host)
                .map(|(webhook, secret)| {
                    made.push(Made {
                        id: get_str(&webhook, "id").unwrap().to_owned(),
                        endpoint: get_str(&webhook, "endpointId").unwrap().to_owned(),
                        secret: secret.clone(),
                    });
                    credential_pair(webhook, Some(secret))
                }),
            "update" => manager
                .update(&text_of(&op, "id"), &op["input"], &mut host)
                .map(|found| found.map_or(Value::Null, Value::Object)),
            "remove" => manager
                .remove(&text_of(&op, "id"), &mut host)
                .map(Value::Bool),
            "rotate" => {
                let id = text_of(&op, "id");
                manager
                    .rotate_secret(&id, &mut host)
                    .map(|found| match found {
                        Some((webhook, secret)) => {
                            if let Some(entry) = made.iter_mut().find(|entry| entry.id == id) {
                                entry.secret = secret.clone();
                            }
                            credential_pair(webhook, Some(secret))
                        }
                        None => Value::Null,
                    })
            }
            "current" => Ok(manager
                .current_secret(&text_of(&op, "id"))
                .map_or(Value::Null, |(webhook, secret)| {
                    credential_pair(webhook, secret)
                })),
            "removeForBot" => manager
                .remove_for_bot(&text_of(&op, "botId"), &mut host)
                .map(|()| Value::Null),
            "authorize" => Ok(Value::Bool(
                manager.authorize(&text_of(&op, "endpoint"), &text_of(&op, "secret")),
            )),
            "receive" => manager
                .receive(
                    &text_of(&op, "endpoint"),
                    &text_of(&op, "secret"),
                    &event(&op["event"]),
                    &mut host,
                )
                .map(Value::Object),
            "test" => {
                let payload = op.get("payload").cloned().unwrap_or_else(
                    || json!({ "event": "openmaus.test", "message": "Test webhook delivery" }),
                );
                manager
                    .test(&text_of(&op, "id"), payload, &mut host)
                    .map(|found| found.map_or(Value::Null, Value::Object))
            }
            "recordRejected" => manager
                .record_rejected(
                    &text_of(&op, "endpoint"),
                    op["status"].as_u64().unwrap() as u16,
                    &text_of(&op, "reason"),
                    &event(&op["event"]),
                    &mut host,
                )
                .map(|found| found.map_or(Value::Null, Value::Object)),
            "recordUnauthorized" => Ok(manager
                .record_unauthorized(&text_of(&op, "endpoint"), &event(&op["event"]), &mut host)
                .map_or(Value::Null, Value::Object)),
            "list" => Ok(Value::Array(
                manager.list().into_iter().map(Value::Object).collect(),
            )),
            "listAttempts" => Ok(Value::Array(
                manager
                    .list_attempts()
                    .into_iter()
                    .map(Value::Object)
                    .collect(),
            )),
            other => panic!("unknown op {other}"),
        };
        let mut result = match outcome {
            Ok(value) => json!({ "value": js_ordered(&value) }),
            Err(Refusal::Status(status, message)) => {
                json!({ "status": status, "message": message })
            }
            Err(Refusal::NotPorted(reason)) => panic!("{}: not ported: {reason}", case["name"]),
        };
        result["emits"] = Value::Array(host.emits[emits..].iter().map(js_ordered).collect());
        result["posts"] = Value::Array(host.posts[posts..].to_vec());
        results.push(result);
    }
    let read = |path: &str| std::fs::read_to_string(dir.join(path)).ok();
    let (file, key_file) = (read(WEBHOOKS_FILE), read(seal::WEBHOOK_KEY_FILE));
    let _ = std::fs::remove_dir_all(&dir);
    (results, file, key_file)
}

/// The recorded results and file in the form they are compared in.
fn normalized(results: &[Value], file: Option<&str>) -> String {
    let mut tokens = Tokens::new();
    let results: Vec<Value> = results.iter().map(|result| tokens.value(result)).collect();
    let file = file.map(|text| tokens.file(text));
    serde_json::to_string_pretty(&json!({ "results": results, "file": file })).unwrap()
}

#[test]
fn replays_the_recorded_manager_cases() {
    let recorded: Value =
        serde_json::from_str(include_str!("../../tests/data/webhooks-cases.json")).unwrap();
    let key_pattern = Regex::new(r"^[0-9a-f]{64}\n$").unwrap();
    let cases = recorded["cases"].as_array().unwrap();
    assert!(cases.len() >= 20);
    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let (results, file, key_file) = replay(case);
        let expected = normalized(case["results"].as_array().unwrap(), case["file"].as_str());
        let actual = normalized(&results, file.as_deref());
        if expected != actual {
            let at = expected
                .lines()
                .zip(actual.lines())
                .position(|(a, b)| a != b)
                .unwrap_or(0);
            let around = |text: &str| {
                text.lines()
                    .skip(at.saturating_sub(8))
                    .take(16)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            failures.push(format!(
                "{name}: differs at line {at}\n--- original\n{}\n--- port\n{}",
                around(&expected),
                around(&actual)
            ));
            continue;
        }
        // A key the case started with stays as it was; one made here is 32 random bytes in hex.
        let kept_key = case["files"]
            .get(seal::WEBHOOK_KEY_FILE)
            .and_then(Value::as_str);
        let key_ok = match (case["key"].as_str(), key_file.as_deref(), kept_key) {
            (Some(expected), Some(actual), Some(_)) => expected == actual,
            (Some(_), Some(actual), None) => key_pattern.is_match(actual),
            (None, None, _) => true,
            _ => false,
        };
        if !key_ok {
            failures.push(format!(
                "{name}: webhook-key {:?} vs {:?}",
                case["key"], key_file
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n\n")
    );
}

/// The original's seal of a secret, with its key and nonce, is the port's byte for byte, and the
/// port opens it.
#[test]
fn seals_as_the_original_does() {
    let recorded: Value =
        serde_json::from_str(include_str!("../../tests/data/webhooks-cases.json")).unwrap();
    let key_hex = recorded["key"].as_str().unwrap();
    let key: [u8; 32] = (0..32)
        .map(|at| u8::from_str_radix(&key_hex[at * 2..at * 2 + 2], 16).unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let case = recorded["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "secrets: what a saved webhook keeps")
        .unwrap();
    let file: Value =
        serde_json::from_str(case["files"]["webhooks.json"].as_str().unwrap()).unwrap();
    let nonce: [u8; 12] = [
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67,
    ];
    for (webhook, secret) in file["webhooks"]
        .as_array()
        .unwrap()
        .iter()
        .zip(["whsec_kept", "whsec_other"])
    {
        let sealed = webhook["sealedSecret"].as_str().unwrap();
        assert_eq!(
            seal::base64_standard(&seal::seal_with(&key, &nonce, secret.as_bytes())),
            sealed
        );
        let dir = std::env::temp_dir().join(format!("orb-webhooks-seal-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(seal::WEBHOOK_KEY_FILE), format!("{key_hex}\n")).unwrap();
        assert_eq!(
            seal::unseal(&dir, Some(sealed), &seal::hash_secret(secret)).as_deref(),
            Some(secret)
        );
        assert_eq!(
            seal::unseal(&dir, Some(sealed), &seal::hash_secret("whsec_else")),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
