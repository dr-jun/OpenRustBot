//! Replays what the original answered on the F35 routes (`tests/data/f35-cases.json`, recorded by
//! `scripts/record-f35.mjs` from the original's own route handlers): every request through
//! [`App::handle`] on one place, and what `places-elsewhere.json` and `bot-link-ended.json` read
//! back as through their modules.
//!
//! A request whose answer would reach out or lend (`effect`: dialling a Cloud, telling one its link
//! ended, pairing a computer, lending one) must be refused as not ported here. A request the
//! original's route passes on must be passed on, or, for the shared computers' paths (which no
//! later route takes), answered as the original's last answer, `404 no route`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use super::{Answer, Incoming};
use crate::config::Settings;
use crate::js::{Obj, stringify_raw};
use crate::js_text::json_parse;
use crate::places_elsewhere::{PlacesElsewhere, parse_stored};
use crate::turn::App;
use crate::visibility::Viewer;

/// The place identity the recorder gave the original.
const ENVIRONMENT: &str = "00000000-0000-4000-8000-0000000000e5";

fn cases() -> Value {
    serde_json::from_str(include_str!("../../tests/data/f35-cases.json")).expect("recorded cases")
}

fn place() -> (Arc<App>, PathBuf) {
    let dir = std::env::temp_dir().join(format!("orb-f35-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("a folder");
    std::fs::write(
        dir.join("config.json"),
        r#"{"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
    )
    .expect("config.json");
    std::fs::write(dir.join("environment-id"), ENVIRONMENT).expect("environment-id");
    let env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
    let app = App::open(Settings::load(&dir, &env).expect("settings")).expect("a place");
    (app, dir)
}

/// A recorded text, or one kept as `[before, run of x, after]`.
fn text(case: &Value, key: &str) -> Option<String> {
    if let Some(text) = case.get(key).and_then(Value::as_str) {
        return Some(text.to_owned());
    }
    let packed = case.get(format!("{key}Packed"))?.as_array()?;
    Some(format!(
        "{}{}{}",
        packed[0].as_str()?,
        "x".repeat(usize::try_from(packed[1].as_u64()?).ok()?),
        packed[2].as_str()?
    ))
}

struct Said {
    status: u16,
    body: String,
    no_store: bool,
}

async fn ask(app: &Arc<App>, method: &str, target: &str, admin: bool, case: &Value) -> Answer {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let header = |name: &str| {
        case.pointer(&format!("/headers/{name}"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let body = text(case, "body").unwrap_or_default();
    app.handle(Incoming {
        method,
        path,
        query,
        last_event_id: None,
        viewer: Viewer::All,
        is_admin: true,
        is_paired_session: admin,
        companion: false,
        actor_key: None,
        sender: None,
        session_id: None,
        session_live: None,
        authorization: None,
        content_type: header("content-type"),
        content_length: None,
        range: None,
        computer_secret: header("x-omb-computer-secret"),
        if_none_match: None,
        companion_device: None,
        has_origin: false,
        is_same_origin: true,
        is_service: false,
        companion_device_header: None,
        body: body.as_bytes(),
        body_too_large: false,
    })
    .await
}

fn said(answer: Answer) -> Option<Said> {
    match answer {
        Answer::Json(status, body) => Some(Said {
            status,
            body,
            no_store: false,
        }),
        Answer::Bytes {
            status,
            headers,
            body,
        } => Some(Said {
            status,
            body: String::from_utf8(body).expect("UTF-8"),
            no_store: headers
                .iter()
                .any(|(name, value)| name == "cache-control" && value == "no-store"),
        }),
        _ => None,
    }
}

/// A kept `places-elsewhere.json` without its `at`, which is the clock's.
fn without_at(file: &str) -> &str {
    let cut = file.rfind(",\"at\":").expect("an at");
    assert!(
        file[cut + 6..file.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_digit()),
        "{file}"
    );
    &file[..cut]
}

fn write_or_remove(path: &Path, text: Option<&str>) {
    match text {
        Some(text) => std::fs::write(path, text).expect("written"),
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[tokio::test]
async fn recorded_f35_requests_replay() {
    let cases = cases();
    let (app, dir) = place();
    let kept = dir.join(crate::places_elsewhere::FILE);
    let ended = dir.join(crate::bot_link::ENDED_FILE);
    let routes = cases["routes"].as_array().expect("routes");
    assert!(routes.len() > 2000);
    let mut different: Vec<String> = Vec::new();
    let mut unknown = 0;
    for case in routes {
        let method = case["method"].as_str().expect("method");
        let target = case["path"].as_str().expect("path");
        let admin = case["auth"] == "admin";
        write_or_remove(&ended, case.get("ended").and_then(Value::as_str));
        let _ = std::fs::remove_file(&kept);
        let answer = ask(&app, method, target, admin, case).await;
        if case.get("pass") == Some(&Value::Bool(true)) {
            match (case["route"].as_str(), answer) {
                (Some("bot-moves" | "shared"), Answer::Json(404, body)) => {
                    let path = target.split('?').next().unwrap_or(target);
                    assert_eq!(
                        body,
                        stringify_raw(
                            &serde_json::json!({ "error": format!("no route: {method} {path}") })
                        ),
                        "{case}"
                    );
                }
                (_, other) => panic!(
                    "{case}: passed on by the original, here {:?}",
                    said(other).map(|s| (s.status, s.body))
                ),
            }
            continue;
        }
        if case.get("effect").is_some() {
            assert!(
                matches!(answer, Answer::NotPorted(_)),
                "{case}: not refused as not ported"
            );
            continue;
        }
        // An address whose host the two URL parsers may read apart is refused as not ported.
        if matches!(answer, Answer::NotPorted(_))
            && let Some(body) = text(case, "body").as_deref().and_then(json_parse)
            && let Some(crate::bot_link::Switch::On { origin }) =
                crate::bot_link::parse_switch(&body)
            && crate::bot_link::origin_reach(&origin) == crate::bot_link::Reach::Unknown
        {
            unknown += 1;
            continue;
        }
        let Some(said) = said(answer) else {
            panic!("{case}: no answer of the original's kind");
        };
        if said.status != case["status"].as_u64().expect("status") as u16
            || said.body != case["answer"].as_str().expect("answer")
            || said.no_store != case.get("cache").is_some()
        {
            different.push(format!("{case}\n  here: {} {}", said.status, said.body));
            continue;
        }
        // What a save left: the same bytes but for the clock, and read back as written.
        let file = std::fs::read_to_string(&kept).ok();
        match text(case, "file") {
            Some(recorded) => {
                let file = file.unwrap_or_else(|| panic!("{case}: nothing saved"));
                assert_eq!(without_at(&file), without_at(&recorded), "{case}");
                let back = said_back(&app).await;
                assert_eq!(back, file, "{case}: read back");
            }
            None => assert_eq!(file, None, "{case}: saved"),
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(unknown <= 3, "{unknown} addresses refused as not ported");
    assert!(
        different.is_empty(),
        "{} answered otherwise:\n{}",
        different.len(),
        different.join("\n")
    );
}

/// What the recorder did not ask: half of a surrogate pair in what `places-elsewhere.json` would
/// keep or show (not ported), and the shared computers' four-megabyte body.
#[tokio::test]
async fn unrecorded_bodies() {
    let json_body = |body: String| serde_json::json!({ "body": body, "headers": { "content-type": "application/json" } });
    let half = r#"{"v":1,"self":{"name":"\ud800","kind":"computer"},"places":[]}"#;
    let (app, dir) = place();
    let kept = dir.join(crate::places_elsewhere::FILE);
    let answer = ask(
        &app,
        "PUT",
        "/api/places/elsewhere",
        false,
        &json_body(half.into()),
    )
    .await;
    assert!(matches!(answer, Answer::NotPorted(_)));
    assert!(!kept.exists());
    let _ = std::fs::remove_dir_all(&dir);

    let (app, dir) = place();
    let half_kept = r#"{"v":1,"self":{"name":"\ud800","kind":"computer"},"places":[],"at":1}"#;
    std::fs::write(dir.join(crate::places_elsewhere::FILE), half_kept).expect("written");
    let answer = ask(&app, "GET", "/api/places/elsewhere", false, &Value::Null).await;
    assert!(matches!(answer, Answer::NotPorted(_)));
    let _ = std::fs::remove_dir_all(&dir);

    let (app, dir) = place();
    let poll = "/api/shared-computers/00000000-0000-4000-8000-0000000000c1/poll";
    let at_cap = format!(r#"{{"pad":"{}"}}"#, "x".repeat(4_000_000 - 10));
    assert_eq!(at_cap.len(), 4_000_000);
    let said_at_cap =
        said(ask(&app, "POST", poll, true, &json_body(at_cap)).await).expect("an answer");
    assert_eq!(
        (said_at_cap.status, said_at_cap.body.as_str()),
        (
            403,
            r#"{"error":"Shared computer is disconnected or not authorized"}"#
        )
    );
    let over = format!(r#"{{"pad":"{}"}}"#, "x".repeat(4_000_000 - 9));
    let said_over = said(ask(&app, "POST", poll, true, &json_body(over)).await).expect("an answer");
    assert_eq!(
        (said_over.status, said_over.body.as_str()),
        (413, r#"{"error":"body too large"}"#)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

async fn said_back(app: &Arc<App>) -> String {
    let answer = ask(app, "GET", "/api/places/elsewhere", false, &Value::Null).await;
    said(answer).expect("an answer").body
}

#[test]
fn recorded_kept_places_read_back() {
    let cases = cases();
    let stored = cases["stored"].as_array().expect("stored");
    assert!(stored.len() > 200);
    for case in stored {
        let text = case["text"].as_str().expect("text");
        let read = json_parse(text)
            .as_ref()
            .and_then(parse_stored)
            .map(|said| stringify_raw(&said.to_json()));
        assert_eq!(read.as_deref(), case["read"].as_str(), "{case}");
    }
    // Through the module: the file once, then what it said.
    let dir = std::env::temp_dir().join(format!("orb-f35-kept-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("a folder");
    let file = dir.join(crate::places_elsewhere::FILE);
    std::fs::write(&file, stored[0]["text"].as_str().expect("text")).expect("written");
    let mut places = PlacesElsewhere::new(&dir);
    let first = places.read().clone();
    std::fs::write(&file, "{}").expect("written");
    assert_eq!(*places.read(), first);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn recorded_mentions_are_told() {
    let cases = cases();
    let mentioned = cases["mentioned"].as_array().expect("mentioned");
    let mut told = 0;
    for case in mentioned {
        let known = json_parse(case["said"].as_str().expect("said"))
            .as_ref()
            .and_then(parse_stored)
            .expect("a kept file");
        let here: Vec<Obj> = case["here"]
            .as_array()
            .expect("here")
            .iter()
            .map(|name| {
                let mut bot = Obj::new();
                bot.insert("name".into(), name.clone());
                bot
            })
            .collect();
        for line in case["lines"].as_array().expect("lines") {
            let (text, line) = (
                line[0].as_str().expect("text"),
                line[1].as_str().expect("line"),
            );
            assert_eq!(
                crate::places_elsewhere::mentioned_in(&known, text, &here),
                line,
                "{text} with {}",
                case["said"]
            );
            told += usize::from(!line.is_empty());
        }
    }
    assert!(told > 300);
}

#[test]
fn recorded_ended_links_are_listed() {
    let cases = cases();
    let dir = std::env::temp_dir().join(format!("orb-f35-ended-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("a folder");
    let file = dir.join(crate::bot_link::ENDED_FILE);
    for case in cases["ended"].as_array().expect("ended") {
        write_or_remove(&file, case.get("text").and_then(Value::as_str));
        let now = case["now"].as_f64().expect("now");
        let ended = crate::bot_link::read_ended(&dir, now).expect("read");
        assert_eq!(
            stringify_raw(&crate::bot_link::off_status(&ended)),
            case["status"].as_str().expect("status"),
            "{case}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
