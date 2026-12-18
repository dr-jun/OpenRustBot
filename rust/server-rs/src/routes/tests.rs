use super::*;
use std::collections::HashMap;

use super::bot_messages::PINNED_CLIENT_THREAD_ERROR;
use crate::config::Settings;
use crate::js::get_str;

fn place() -> (Arc<App>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("orb-routes-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("a folder");
    std::fs::write(
        dir.join("config.json"),
        r#"{"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
    )
    .expect("config.json");
    let env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
    let app = App::open(Settings::load(&dir, &env).expect("settings")).expect("a place");
    (app, dir)
}

async fn call_as_admin(
    app: &Arc<App>,
    viewer: Viewer,
    is_admin: bool,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, Value) {
    let is_paired_session = matches!(viewer, Viewer::Member { .. });
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let request = Incoming {
        method,
        path,
        query,
        last_event_id: None,
        viewer,
        is_admin,
        is_paired_session,
        companion: false,
        actor_key: is_paired_session.then(|| auth_rs::person_key("test-session", None)),
        sender: None,
        session_id: None,
        session_live: None,
        authorization: None,
        content_type: None,
        content_length: None,
        range: None,
        if_none_match: None,
        companion_device: None,
        has_origin: false,
        is_same_origin: true,
        is_service: false,
        companion_device_header: None,
        computer_secret: None,
        body: body.as_bytes(),
        body_too_large: false,
    };
    match app.handle(request).await {
        Answer::Json(status, body) => (status, serde_json::from_str(&body).expect("JSON")),
        Answer::Bytes { status, body, .. } => (
            status,
            serde_json::from_slice(&body)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned())),
        ),
        Answer::Empty(status, _) => (status, Value::Null),
        Answer::NotPorted(reason) => (501, json!({ "notPorted": reason })),
        Answer::Events(_) => (200, json!("events")),
        Answer::Pass => (0, Value::Null),
    }
}

async fn call_as(
    app: &Arc<App>,
    viewer: Viewer,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, Value) {
    let is_admin = matches!(viewer, Viewer::All);
    call_as_admin(app, viewer, is_admin, method, path, body).await
}

async fn call(app: &Arc<App>, method: &str, path: &str, body: &str) -> (u16, Value) {
    call_as(app, Viewer::All, method, path, body).await
}

#[tokio::test]
async fn a_new_place_has_its_mausbot_and_takes_bots_threads_and_deletions() {
    let (app, dir) = place();
    let (status, listed) = call(&app, "GET", "/api/bots?messages=0", "").await;
    assert_eq!(status, 200);
    assert_eq!(listed["bots"].as_array().map(Vec::len), Some(1));
    assert_eq!(listed["bots"][0]["name"], json!("MausBot"));
    assert_eq!(listed["bots"][0]["chiefOfStaff"], json!(true));
    assert_eq!(listed["bots"][0]["hasMore"], json!(true));
    assert_eq!(listed["together"], json!({ "newBot": true }));

    let (status, made) = call(&app, "POST", "/api/bots", r#"{"name":"Probe"}"#).await;
    assert_eq!(status, 201);
    let bot = &made["bot"];
    let keys: Vec<&str> = bot
        .as_object()
        .expect("a bot")
        .keys()
        .map(String::as_str)
        .collect();
    // The key order recorded from the original's answer to the same request.
    assert_eq!(
        keys,
        [
            "id",
            "threadId",
            "name",
            "title",
            "description",
            "soul",
            "soulHash",
            "notifications",
            "color",
            "mascotBody",
            "unread",
            "modelSelection",
            "createdAt",
            "avatarUrl",
            "autoApprove",
            "approvalMode",
            "waitingForTeammates",
            "mainThreadId",
            "tasks",
            "messages",
            "activeLeafId"
        ]
    );
    assert_eq!(bot["approvalMode"], json!("full"));
    assert_eq!(bot["messages"][0]["kind"], json!("text"));
    let (bot_id, main) = (
        bot["id"].as_str().expect("id").to_owned(),
        bot["threadId"].as_str().expect("thread").to_owned(),
    );

    let (status, task) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/tasks"),
        r#"{"title":"Sibling"}"#,
    )
    .await;
    assert_eq!(status, 201);
    assert_eq!(task["task"]["title"], json!("Sibling"));
    assert_eq!(task["bot"]["threadId"], task["task"]["threadId"]);
    let sibling = task["task"]["threadId"]
        .as_str()
        .expect("thread")
        .to_owned();

    let body = json!({ "threadIds": [main, main, "missing"] }).to_string();
    let (status, deleted) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/tasks/delete"),
        &body,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(deleted["deleted"], json!([main]));
    assert_eq!(
        deleted["refused"],
        json!([{ "threadId": "missing", "reason": "not-found" }])
    );
    assert_eq!(deleted["bot"]["threadId"], json!(sibling));

    // What is saved is what a restart reads.
    drop(app);
    let env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
    let again = App::open(Settings::load(&dir, &env).expect("settings")).expect("the place again");
    let (_, listed) = call(&again, "GET", "/api/bots?messages=0", "").await;
    let names: Vec<&str> = listed["bots"]
        .as_array()
        .expect("bots")
        .iter()
        .filter_map(|bot| bot["name"].as_str())
        .collect();
    assert_eq!(names, ["Probe", "MausBot"]);
    assert_eq!(listed["bots"][0]["tasks"].as_array().map(Vec::len), Some(1));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_bot_and_a_thread_are_changed_and_what_is_not_ported_is_said() {
    let (app, dir) = place();
    let (_, made) = call(&app, "POST", "/api/bots", r#"{"name":"Probe"}"#).await;
    let (bot_id, thread) = (
        made["bot"]["id"].as_str().expect("id").to_owned(),
        made["bot"]["threadId"].as_str().expect("thread").to_owned(),
    );
    let bot = format!("/api/bots/{bot_id}");
    let (status, changed) = call(
        &app,
        "PATCH",
        &bot,
        r#"{"name":"Renamed","soul":"Be brief.","color":"teal","pinned":true}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(changed["bot"]["name"], json!("Renamed"));
    assert_eq!(changed["bot"]["color"], json!("teal"));
    assert_eq!(changed["bot"]["pinned"], json!(true));
    assert_eq!(changed["bot"]["soulDrift"], json!(false));
    assert_eq!(
        changed["bot"]["soulHash"],
        json!(crate::store::soul_hash("Be brief."))
    );
    // The standing instructions are mirrored, and the change is in the bot's history.
    let folder = dir.join("bots").join(&bot_id);
    assert_eq!(
        std::fs::read_to_string(folder.join("SOUL.md"))
            .ok()
            .as_deref(),
        Some("Be brief.")
    );
    let history = std::fs::read_to_string(folder.join("history.ndjson")).expect("history");
    assert_eq!(history.lines().count(), 2);

    let cases: [(&str, u16, Value); 8] = [
        (
            r#"{"color":"mauve"}"#,
            400,
            json!({ "error": "color must be green, blue, red, orange, purple, cyan, pink, yellow, teal, coral, silver, or chrome" }),
        ),
        (
            r#"{"threadId":"t"}"#,
            400,
            json!({ "error": "threadId goes with modelSelection" }),
        ),
        (
            r#"{"sidebarHidden":true}"#,
            400,
            json!({ "error": "Only MausBot is hidden this way; archive or delete other bots." }),
        ),
        (
            r#"{"name":" "}"#,
            400,
            json!({ "error": "name must not be empty" }),
        ),
        (
            r#"{"computer":"nowhere"}"#,
            400,
            json!({ "error": "computer must be null (Auto), cloud, vm, local, browser, or off" }),
        ),
        (
            r#"{"mainThreadChoice":"nope"}"#,
            400,
            json!({ "error": "mainThreadChoice must be one of this bot's conversations" }),
        ),
        ("[]", 400, json!({ "error": "body must be a JSON object" })),
        (r#"{"computer":null}"#, 200, Value::Null),
    ];
    for (body, status, answer) in cases {
        let (got, said) = call(&app, "PATCH", &bot, body).await;
        assert_eq!(got, status, "{body}");
        if !answer.is_null() {
            assert_eq!(said, answer, "{body}");
        }
    }
    // Ported F06 settings work on a bot here, and missing bots return 404.
    assert_eq!(
        call(&app, "PATCH", &bot, r#"{"computer":"off"}"#).await.0,
        200
    );
    assert_eq!(
        call(&app, "PATCH", &bot, r#"{"section":"Ops"}"#).await.0,
        200
    );
    assert_eq!(
        call(&app, "PATCH", "/api/bots/nope", r#"{"section":"Ops"}"#).await,
        (404, json!({ "error": "no such bot" }))
    );
    // Asked for and not ported: said so on a bot here, and the original's to answer elsewhere.
    assert_eq!(
        call(&app, "PATCH", &bot, r#"{"vpsAlias":"box1"}"#).await.0,
        501
    );
    assert_eq!(
        call(
            &app,
            "PATCH",
            &bot,
            r#"{"modelSelection":{"instanceId":"claude","model":"claude-sonnet-4-6"},"requireAvailableModel":true}"#,
        )
        .await
        .0,
        501
    );
    assert_eq!(
        call(&app, "PATCH", "/api/bots/nope", r#"{"vpsAlias":"box1"}"#)
            .await
            .0,
        0
    );
    assert_eq!(
        call(&app, "PATCH", "/api/bots/nope", r#"{"computer":"cloud"}"#).await,
        (404, json!({ "error": "no such bot" }))
    );

    let task = format!("{bot}/tasks/{thread}");
    let (status, changed) = call(
        &app,
        "PATCH",
        &task,
        r#"{"title":"  Plans  ","pinned":true,"link":" HTTP://Example.com:80/a b ","snoozedUntil":0}"#,
    )
    .await;
    assert_eq!(status, 200);
    let keys: Vec<&str> = changed
        .as_object()
        .expect("an answer")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["task", "bot"]);
    assert_eq!(changed["task"]["title"], json!("Plans"));
    assert_eq!(changed["task"]["pinned"], json!(true));
    assert_eq!(changed["task"]["link"], json!("http://example.com/a%20b"));
    assert_eq!(changed["task"]["snoozedUntil"], json!(0));
    let (_, unpinned) = call(&app, "PATCH", &task, r#"{"pinned":false,"link":null}"#).await;
    assert_eq!(unpinned["task"].get("pinned"), None);
    assert_eq!(unpinned["task"].get("link"), None);
    assert_eq!(unpinned["task"]["linkAuto"], json!(false));
    let refused: [(&str, u16, &str); 6] = [
        (r#"{"nope":1}"#, 400, "unsupported thread setting"),
        (r#"{"title":5}"#, 400, "title must be a string"),
        (r#"{"pinned":"x"}"#, 400, "pinned must be a boolean"),
        (
            r#"{"archivedAt":-1}"#,
            400,
            "archivedAt must be a timestamp, or null to unarchive",
        ),
        (
            r#"{"link":"ftp://x"}"#,
            400,
            "link must be an http(s) address of at most 2048 characters, or null to remove it",
        ),
        (
            r#"{"pinnedMessageId":"nope"}"#,
            400,
            "pinnedMessageId must belong to this thread",
        ),
    ];
    for (body, status, error) in refused {
        assert_eq!(
            call(&app, "PATCH", &task, body).await,
            (status, json!({ "error": error })),
            "{body}"
        );
    }
    assert_eq!(
        call(&app, "PATCH", &task, r#"{"surface":"browser"}"#)
            .await
            .0,
        200
    );
    assert_eq!(
        call(
            &app,
            "PATCH",
            &task,
            r#"{"modelSelection":{"instanceId":"claude","model":"claude-sonnet-4-6"},"requireAvailableModel":true}"#,
        )
        .await
        .0,
        501
    );
    assert_eq!(
        call(&app, "PATCH", &task, r#"{"link":"https://é.example/"}"#)
            .await
            .0,
        501
    );
    assert_eq!(
        call(
            &app,
            "PATCH",
            &format!("{bot}/tasks/nope"),
            r#"{"surface":"browser"}"#
        )
        .await,
        (404, json!({ "error": "no such task" }))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_thread_is_opened_and_deleted_and_a_bot_is_deleted_with_what_it_kept() {
    let (app, dir) = place();
    let (_, made) = call(&app, "POST", "/api/bots", r#"{"name":"Probe"}"#).await;
    let (bot_id, main) = (
        made["bot"]["id"].as_str().expect("id").to_owned(),
        made["bot"]["threadId"].as_str().expect("thread").to_owned(),
    );
    let tasks = format!("/api/bots/{bot_id}/tasks");
    let (_, second) = call(&app, "POST", &tasks, r#"{"title":"Second"}"#).await;
    let second = second["task"]["threadId"]
        .as_str()
        .expect("thread")
        .to_owned();

    // Opening a thread makes it the bot's open one, with the page asked for.
    let (status, opened) = call(&app, "POST", &format!("{tasks}/{main}"), "").await;
    assert_eq!(status, 200);
    assert_eq!(opened["bot"]["threadId"], json!(main));
    assert_eq!(opened["bot"]["messages"].as_array().map(Vec::len), Some(1));
    assert_eq!(opened["bot"].get("hasMore"), None);
    let (_, settings) = call(&app, "POST", &format!("{tasks}/{second}?messages=0"), "").await;
    assert_eq!(settings["bot"]["threadId"], json!(second));
    assert_eq!(settings["bot"].get("messages"), None);
    assert_eq!(
        call(&app, "POST", &format!("{tasks}/{second}?messages=abc"), "").await,
        (
            400,
            json!({ "error": "messages must be a non-negative whole number" })
        )
    );
    assert_eq!(
        call(&app, "POST", &format!("{tasks}/nope"), "").await,
        (404, json!({ "error": "no such task" }))
    );
    assert_eq!(
        call(&app, "POST", "/api/bots/nope/tasks/t", "").await,
        (404, json!({ "error": "no such bot" }))
    );

    // A thread is deleted on its own; the bot shows the one that is left.
    let (status, left) = call(&app, "DELETE", &format!("{tasks}/{second}"), "").await;
    assert_eq!(status, 200);
    assert_eq!(left["bot"]["threadId"], json!(main));
    assert_eq!(
        call(&app, "DELETE", &format!("{tasks}/{second}"), "").await,
        (404, json!({ "error": "no such task" }))
    );
    assert_eq!(
        call(&app, "DELETE", "/api/bots/nope/tasks/t", "").await,
        (404, json!({ "error": "no such task" }))
    );

    // The notification feed: one entry read, then all.
    assert_eq!(
        call(&app, "POST", "/api/notifications/nope/read", "").await,
        (
            404,
            json!({ "error": "no such notification", "errorKey": "serverError.notification.missing" })
        )
    );
    assert_eq!(
        call(&app, "POST", "/api/notifications/read-all", "").await,
        (200, json!({ "ok": true }))
    );

    // A bot goes with its conversations and its folder; MausBot never does.
    let folder = dir.join("bots").join(&bot_id);
    assert!(folder.join("SOUL.md").exists());
    assert_eq!(
        call(&app, "DELETE", &format!("/api/bots/{bot_id}"), "").await,
        (200, json!({ "ok": true }))
    );
    assert!(!folder.exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("browser-cleanups.json"))
            .ok()
            .as_deref(),
        Some("[]")
    );
    assert_eq!(
        call(&app, "DELETE", &format!("/api/bots/{bot_id}"), "").await,
        (404, json!({ "error": "no such bot" }))
    );
    assert_eq!(
        call(&app, "GET", &format!("/api/bots/{bot_id}"), "")
            .await
            .0,
        404
    );
    let (_, listed) = call(&app, "GET", "/api/bots?messages=0", "").await;
    let home = listed["bots"][0]["id"]
        .as_str()
        .expect("MausBot")
        .to_owned();
    let (status, refused) = call(&app, "DELETE", &format!("/api/bots/{home}"), "").await;
    assert_eq!(status, 409);
    assert!(
        refused["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("MausBot can't be deleted or archived."))
    );
    // Browser data still waiting to be erased is the desktop app's to settle.
    std::fs::write(dir.join("browser-cleanups.json"), r#"[{"requestId":"r"}]"#).expect("a ledger");
    let (_, other) = call(&app, "POST", "/api/bots", r#"{"name":"Other"}"#).await;
    let other = other["bot"]["id"].as_str().expect("id").to_owned();
    assert_eq!(
        call(&app, "DELETE", &format!("/api/bots/{other}"), "")
            .await
            .0,
        501
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The answers of `POST /api/bots/:id/interrupt` as recorded from the original with nothing
/// running (`SCENARIO=hold scripts/owned-diff.sh` compares the stop of a running turn).
#[tokio::test]
async fn a_stop_is_refused_or_reaches_nothing_as_the_original_answers() {
    let (app, dir) = place();
    let (_, made) = call(&app, "POST", "/api/bots", r#"{"name":"Stopper"}"#).await;
    let (bot, thread) = (
        made["bot"]["id"].as_str().unwrap().to_owned(),
        made["bot"]["threadId"].as_str().unwrap().to_owned(),
    );
    let stop = format!("/api/bots/{bot}/interrupt");
    let named = |turn: &str| format!(r#"{{"threadId":"{thread}","turnId":{turn}}}"#);
    let long = format!("\"{}\"", "x".repeat(201));
    let cases: Vec<(&str, String, u16, Value)> = vec![
        (
            "/api/bots/nope/interrupt",
            "not json".into(),
            404,
            json!({ "error": "no such bot" }),
        ),
        (
            &stop,
            "not json".into(),
            400,
            json!({ "error": "invalid JSON body" }),
        ),
        (
            &stop,
            "[]".into(),
            400,
            json!({ "error": "body must be a JSON object" }),
        ),
        (
            &stop,
            r#"{"threadId":5}"#.into(),
            400,
            json!({ "error": "threadId must be a task id" }),
        ),
        (
            &stop,
            r#"{"threadId":"not a task id"}"#.into(),
            400,
            json!({ "error": "threadId must be a task id" }),
        ),
        (
            &stop,
            named("7"),
            400,
            json!({ "error": "turnId must name a turn" }),
        ),
        (
            &stop,
            named(&long),
            400,
            json!({ "error": "turnId must name a turn" }),
        ),
        (
            &stop,
            named("\"\""),
            400,
            json!({ "error": "turnId must name a turn" }),
        ),
        (
            &stop,
            r#"{"threadId":"slice2-missing"}"#.into(),
            409,
            json!({ "error": "the bot switched tasks before it could be interrupted" }),
        ),
        // A Stop that names a turn reaches it only while it is the thread's live turn.
        (
            &stop,
            named("\"a-turn-that-is-over\""),
            200,
            json!({ "ok": true, "outcome": "already-stopped" }),
        ),
        // One that names none reaches whatever runs: here nothing, and it is no error.
        (
            &stop,
            format!(r#"{{"threadId":"{thread}"}}"#),
            200,
            json!({ "ok": true }),
        ),
        (&stop, String::new(), 200, json!({ "ok": true })),
        (&stop, "null".into(), 200, json!({ "ok": true })),
    ];
    for (path, body, status, answer) in cases {
        assert_eq!(
            call(&app, "POST", path, &body).await,
            (status, answer),
            "POST {path} {body}"
        );
    }
    // Nothing ran, so nothing was written about a stop.
    let written = app.store().messages_for(&thread).expect("messages").clone();
    assert!(
        written
            .iter()
            .all(|message| message.get("requestCancelled").is_none())
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn requests_are_refused_as_the_original_refuses_them() {
    let (app, dir) = place();
    let cases: [(&str, &str, &str, u16, Value); 12] = [
        (
            "POST",
            "/api/bots",
            "not json",
            400,
            json!({ "error": "invalid JSON body" }),
        ),
        (
            "POST",
            "/api/bots",
            "[]",
            400,
            json!({ "error": "bot must be a JSON object" }),
        ),
        (
            "POST",
            "/api/bots",
            r#"{"name":5}"#,
            400,
            json!({ "error": "name must be a string" }),
        ),
        (
            "POST",
            "/api/bots/nope/tasks",
            r#"{"title":"x"}"#,
            404,
            json!({ "error": "no such bot" }),
        ),
        (
            "POST",
            "/api/bots/nope/tasks",
            r#"{"select":1}"#,
            400,
            json!({ "error": "select must be a boolean" }),
        ),
        (
            "POST",
            "/api/bots/nope/tasks/delete",
            r#"{"threadIds":["x"]}"#,
            404,
            json!({ "error": "no such bot" }),
        ),
        (
            "POST",
            "/api/bots/nope/tasks/delete",
            r#"{"threadIds":[]}"#,
            400,
            json!({ "error": "threadIds must be 1-500 thread ids" }),
        ),
        (
            "POST",
            "/api/bots/nope/tasks/x/forks",
            r#"{"messageId":"m"}"#,
            404,
            json!({ "error": "no such conversation" }),
        ),
        (
            "POST",
            "/api/bots/nope/messages",
            r#"{"text":"x"}"#,
            404,
            json!({ "error": "no such bot" }),
        ),
        (
            "POST",
            "/api/bots/nope/messages",
            r#"{"threadId":"t"}"#,
            400,
            json!({ "error": "text required" }),
        ),
        (
            "GET",
            "/api/bots?messages=abc",
            "",
            400,
            json!({ "error": "messages must be a non-negative whole number" }),
        ),
        (
            "GET",
            "/api/bots/nope",
            "",
            404,
            json!({ "error": "no such bot" }),
        ),
    ];
    for (method, path, body, status, answer) in cases {
        assert_eq!(
            call(&app, method, path, body).await,
            (status, answer),
            "{method} {path} {body}"
        );
    }
    let long = json!({ "name": "x".repeat(101) }).to_string();
    let (status, answer) = call(&app, "POST", "/api/bots", &long).await;
    assert_eq!(
        (status, answer["errorKey"].clone()),
        (400, json!("serverError.botDefaults.nameLength"))
    );
    // Asked for, not ported: said so, never approximated.
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/bots",
            r#"{"name":"A","settings":{"toolScope":{"allow":[]}}}"#,
        )
        .await
        .0,
        501
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/bots",
            r#"{"name":"A","modelSelection":{"instanceId":"claude","model":"claude-sonnet-4-6"},"requireAvailableModel":true}"#,
        )
        .await
        .0,
        501
    );
    for (body, error) in [
        (r#"{"title":7}"#, "title must be a string"),
        (r#"{"name":"a\nb"}"#, "name must fit on one line"),
        (
            r#"{"name":"ok","title":"a\u2028b"}"#,
            "title must fit on one line",
        ),
        (r#"{"description":null}"#, "description must be a string"),
    ] {
        assert_eq!(
            call(&app, "POST", "/api/bots", body).await,
            (400, json!({ "error": error })),
            "{body}"
        );
    }
    let long_title = json!({ "title": "t".repeat(201) }).to_string();
    assert_eq!(
        call(&app, "POST", "/api/bots", &long_title).await,
        (
            400,
            json!({ "error": "title must be at most 200 characters" })
        )
    );
    let made =
        r#"{"name":"rust_port_bot","title":"Parity Bot","description":"line one\nline two"}"#;
    let (status, made) = call(&app, "POST", "/api/bots", made).await;
    assert_eq!(status, 201);
    assert_eq!(made["bot"]["title"], json!("Parity Bot"));
    assert_eq!(made["bot"]["description"], json!("line one\nline two"));
    // A bot that says what it is for offers no setup.
    assert_eq!(made["bot"]["messages"][0].get("setupOffer"), None);
    assert_eq!(call(&app, "GET", "/api/seats", "").await.0, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn list_bots_enforces_visibility_member_stripping_sections_and_store_immutability() {
    let (app, dir) = place();
    let (_, b_public) = call(&app, "POST", "/api/bots", r#"{"name":"Public Bot"}"#).await;
    let (_, b_admin) = call(&app, "POST", "/api/bots", r#"{"name":"Admin Bot"}"#).await;
    let (_, b_people) = call(&app, "POST", "/api/bots", r#"{"name":"People Bot"}"#).await;
    let (_, b_corrupt) = call(&app, "POST", "/api/bots", r#"{"name":"Corrupt Bot"}"#).await;
    let public_id = b_public["bot"]["id"].as_str().unwrap().to_owned();
    let admin_id = b_admin["bot"]["id"].as_str().unwrap().to_owned();
    let people_id = b_people["bot"]["id"].as_str().unwrap().to_owned();
    let corrupt_id = b_corrupt["bot"]["id"].as_str().unwrap().to_owned();

    // Write `section-contexts.json` and annotate synthetic `visibility`, `vpsAlias`, `section`.
    let sections_file = dir.join("section-contexts.json");
    std::fs::write(
        &sections_file,
        serde_json::to_string(&json!({
            "version": 1,
            "sections": ["SharedDept", "AdminDept", "TeamDept", "CorruptDept", "UnusedDept"],
            "contexts": {},
            "memoryKeys": {}
        }))
        .unwrap(),
    )
    .unwrap();
    {
        let mut store = app.store();
        for bot in &mut store.bots {
            let id = bot.get("id").and_then(Value::as_str).unwrap_or("");
            if id == public_id {
                bot.insert("visibility".into(), json!("everyone"));
                bot.insert("vpsAlias".into(), json!("prod-box"));
                bot.insert("section".into(), json!("SharedDept"));
            } else if id == admin_id {
                bot.insert("visibility".into(), json!("admins"));
                bot.insert("vpsAlias".into(), json!("secret-box"));
                bot.insert("section".into(), json!("AdminDept"));
            } else if id == people_id {
                bot.insert(
                    "visibility".into(),
                    json!({ "people": ["alice@example.test", "@corp.test"] }),
                );
                bot.insert("vpsAlias".into(), json!("team-box"));
                bot.insert("section".into(), json!("TeamDept"));
            } else if id == corrupt_id {
                bot.insert("visibility".into(), json!({ "people": ["not-an-email"] }));
                bot.insert("section".into(), json!("CorruptDept"));
            } else {
                bot.insert("section".into(), json!("SharedDept"));
            }
        }
    }

    let bots_before = std::fs::read(dir.join("bots.json")).unwrap();
    let sections_before = std::fs::read(&sections_file).unwrap();
    let db_before = std::fs::read(dir.join("messages.db")).unwrap();

    // 1) Admin (`Viewer::All`): sees all 5 bots with `visibility` & `vpsAlias`, all 5 sections.
    let (status, admin_res) = call_as(&app, Viewer::All, "GET", "/api/bots?messages=0", "").await;
    assert_eq!(status, 200);
    assert_eq!(admin_res["bots"].as_array().unwrap().len(), 5);
    assert_eq!(admin_res["computerControl"].as_object().unwrap().len(), 5);
    assert_eq!(
        admin_res["sections"],
        json!([
            "SharedDept",
            "AdminDept",
            "TeamDept",
            "CorruptDept",
            "UnusedDept"
        ])
    );
    let admin_public = admin_res["bots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == public_id)
        .unwrap();
    assert_eq!(admin_public["visibility"], json!("everyone"));
    assert_eq!(admin_public["vpsAlias"], json!("prod-box"));

    // 2) Anonymous client member (`email: None`): sees only MausBot + Public Bot, strips BOTH
    //    `visibility` & `vpsAlias`, filters `computerControl` and `sections`.
    let (status, anon_res) = call_as(
        &app,
        Viewer::Member { email: None },
        "GET",
        "/api/bots?messages=0",
        "",
    )
    .await;
    assert_eq!(status, 200);
    let anon_bots = anon_res["bots"].as_array().unwrap();
    assert_eq!(anon_bots.len(), 2);
    assert!(
        anon_bots
            .iter()
            .all(|b| b["id"] != admin_id && b["id"] != people_id && b["id"] != corrupt_id)
    );
    let anon_public = anon_bots.iter().find(|b| b["id"] == public_id).unwrap();
    assert!(anon_public.get("visibility").is_none());
    assert!(anon_public.get("vpsAlias").is_none());
    assert_eq!(anon_res["computerControl"].as_object().unwrap().len(), 2);
    assert!(anon_res["computerControl"].get(&admin_id).is_none());
    assert_eq!(anon_res["sections"], json!(["SharedDept"]));

    // 3) Named client member (`@corp.test` match): also sees People Bot + `TeamDept`, still
    //    strips `visibility` and `vpsAlias`.
    let (status, corp_res) = call_as(
        &app,
        Viewer::Member {
            email: Some("bob@corp.test".to_owned()),
        },
        "GET",
        "/api/bots?messages=0",
        "",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(corp_res["bots"].as_array().unwrap().len(), 3);
    let corp_people = corp_res["bots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == people_id)
        .unwrap();
    assert!(corp_people.get("visibility").is_none());
    assert!(corp_people.get("vpsAlias").is_none());
    assert_eq!(corp_res["sections"], json!(["SharedDept", "TeamDept"]));

    // 4) `tail=1` without `messages=` matches plain `GET /api/bots`; `messages=0&tail=1` matches `messages=0`.
    let (status, anon_full) =
        call_as(&app, Viewer::Member { email: None }, "GET", "/api/bots", "").await;
    assert_eq!(status, 200);
    let (status, tail_res) = call_as(
        &app,
        Viewer::Member { email: None },
        "GET",
        "/api/bots?tail=1",
        "",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(tail_res, anon_full);
    let (status, tail_zero_res) = call_as(
        &app,
        Viewer::Member { email: None },
        "GET",
        "/api/bots?messages=0&tail=1",
        "",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(tail_zero_res, anon_res);

    // 5) Store files on disk are completely unchanged by all `GET /api/bots` reads.
    assert_eq!(std::fs::read(dir.join("bots.json")).unwrap(), bots_before);
    assert_eq!(std::fs::read(&sections_file).unwrap(), sections_before);
    assert_eq!(std::fs::read(dir.join("messages.db")).unwrap(), db_before);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn list_bots_preserves_two_pass_js_section_order_over_http_route() {
    let (app, dir) = place();
    let (_, b_public) = call(&app, "POST", "/api/bots", r#"{"name":"Public Numeric"}"#).await;
    let (_, b_admin) = call(&app, "POST", "/api/bots", r#"{"name":"Admin Only"}"#).await;
    let public_id = b_public["bot"]["id"].as_str().unwrap().to_owned();
    let admin_id = b_admin["bot"]["id"].as_str().unwrap().to_owned();

    let sections_file = dir.join("section-contexts.json");
    std::fs::write(
        &sections_file,
        r#"{"version":1,"sections":["AdminDept","10","Beta","10"],"contexts":{"Alpha":{"text":"m","updatedAt":5}," 2":{"text":"m","updatedAt":5},"1 ":{"text":"m","updatedAt":5},"Beta ":{"text":"m","updatedAt":5}," 10 ":{"text":"m","updatedAt":5},"01":{"text":"m","updatedAt":5}}}"#,
    )
    .unwrap();
    {
        let mut store = app.store();
        for bot in &mut store.bots {
            let id = bot.get("id").and_then(Value::as_str).unwrap_or("");
            if id == public_id {
                bot.insert("visibility".into(), json!("everyone"));
                bot.insert("section".into(), json!("2"));
            } else if id == admin_id {
                bot.insert("visibility".into(), json!("admins"));
                bot.insert("section".into(), json!("AdminDept"));
            } else {
                bot.insert("section".into(), json!("Alpha"));
            }
        }
    }

    let (status, admin_res) = call_as(&app, Viewer::All, "GET", "/api/bots?messages=0", "").await;
    assert_eq!(status, 200);
    assert_eq!(
        admin_res["sections"],
        json!(["AdminDept", "10", "Beta", "1", "2", "Alpha", "01"])
    );

    let (status, client_res) = call_as(
        &app,
        Viewer::Member { email: None },
        "GET",
        "/api/bots?messages=0",
        "",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(client_res["sections"], json!(["2", "Alpha"]));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unsupported_visibility_objects_survive_admin_patch_response_and_reopen_without_widening() {
    let dir = std::env::temp_dir().join(format!("orb-routes-vis-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.json"),
        r#"{"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
    )
    .unwrap();
    let make_bot = |id: &str, tid: &str, name: &str, vis: Option<Value>, sec: &str| {
        let mut bot = crate::js::obj(json!({
            "id": id,
            "name": name,
            "threadId": tid,
            "color": "green",
            "mascotBody": "round",
            "modelSelection": { "instanceId": "claude", "model": "claude-sonnet-5" },
            "autoApprove": false,
            "soul": "",
            "soulHash": crate::store::soul_hash(""),
            "unread": false,
            "createdAt": 1_790_000_000_000_i64,
            "section": sec,
            "tasks": [{
                "threadId": tid,
                "title": "Main chat",
                "createdAt": 1_790_000_000_000_i64,
                "updatedAt": 1_790_000_000_000_i64,
                "resumeCursors": {},
                "unread": false,
            }],
        }));
        if let Some(vis) = vis {
            bot.insert("visibility".into(), vis);
        }
        Value::Object(bot)
    };
    let seed = vec![
        make_bot("b-missing", "t-missing", "Missing", None, "Open"),
        make_bot("b-null", "t-null", "NullVis", Some(Value::Null), "Open"),
        make_bot(
            "b-everyone",
            "t-everyone",
            "Public",
            Some(json!("everyone")),
            "Open",
        ),
        make_bot(
            "b-admins",
            "t-admins",
            "Admins",
            Some(json!("admins")),
            "AdminOnly",
        ),
        make_bot(
            "b-people",
            "t-people",
            "People",
            Some(json!({ "people": ["alice@example.test"] })),
            "PeopleOnly",
        ),
        make_bot(
            "b-dollar-undef",
            "t-dollar-undef",
            "DollarUndef",
            Some(json!({ "$undefined": true })),
            "SentinelDept",
        ),
        make_bot(
            "b-extra-undef",
            "t-extra-undef",
            "ExtraUndef",
            Some(json!({
                "people": ["alice@example.test"],
                "extra": { "$undefined": true }
            })),
            "ExtraDept",
        ),
    ];
    std::fs::write(dir.join("bots.json"), serde_json::to_string(&seed).unwrap()).unwrap();
    let env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
    let app = App::open(Settings::load(&dir, &env).unwrap()).unwrap();

    // Admin GET /api/bots preserves raw stored visibility objects in the HTTP JSON payload.
    let (status, admin_before) = call(&app, "GET", "/api/bots?messages=0", "").await;
    assert_eq!(status, 200);
    let find = |res: &Value, id: &str| {
        res["bots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == id)
            .cloned()
    };
    assert!(
        find(&admin_before, "b-missing")
            .unwrap()
            .get("visibility")
            .is_none()
    );
    assert_eq!(
        find(&admin_before, "b-null").unwrap()["visibility"],
        Value::Null
    );
    assert_eq!(
        find(&admin_before, "b-dollar-undef").unwrap()["visibility"],
        json!({ "$undefined": true })
    );
    assert_eq!(
        find(&admin_before, "b-extra-undef").unwrap()["visibility"],
        json!({
            "people": ["alice@example.test"],
            "extra": { "$undefined": true }
        })
    );

    // Admin normal PATCH on the unsupported-visibility bots must keep raw visibility in both
    // the PATCH response and bots.json on disk.
    let (status, patched_dollar) = call(
        &app,
        "PATCH",
        "/api/bots/b-dollar-undef",
        r#"{"name":"DollarUndef Renamed","title":"Checked"}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        patched_dollar["bot"]["visibility"],
        json!({ "$undefined": true })
    );
    let (status, patched_extra) = call(
        &app,
        "PATCH",
        "/api/bots/b-extra-undef",
        r#"{"name":"ExtraUndef Renamed","color":"teal"}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        patched_extra["bot"]["visibility"],
        json!({
            "people": ["alice@example.test"],
            "extra": { "$undefined": true }
        })
    );

    // Reopen App from disk and verify admin, anonymous member, and Alice member views.
    drop(app);
    let reopened = App::open(Settings::load(&dir, &env).unwrap()).unwrap();

    let (status, admin_after) = call(&reopened, "GET", "/api/bots?messages=0", "").await;
    assert_eq!(status, 200);
    assert_eq!(
        find(&admin_after, "b-dollar-undef").unwrap()["visibility"],
        json!({ "$undefined": true })
    );
    assert_eq!(
        find(&admin_after, "b-extra-undef").unwrap()["visibility"],
        json!({
            "people": ["alice@example.test"],
            "extra": { "$undefined": true }
        })
    );

    let (status, anon_after) = call_as(
        &reopened,
        Viewer::Member { email: None },
        "GET",
        "/api/bots?messages=0",
        "",
    )
    .await;
    assert_eq!(status, 200);
    let anon_ids: Vec<&str> = anon_after["bots"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["id"].as_str())
        .collect();
    assert_eq!(anon_ids, vec!["b-missing", "b-null", "b-everyone"]);
    assert!(
        find(&anon_after, "b-everyone")
            .unwrap()
            .get("visibility")
            .is_none()
    );
    assert!(
        find(&anon_after, "b-null")
            .unwrap()
            .get("visibility")
            .is_none()
    );

    let (status, alice_after) = call_as(
        &reopened,
        Viewer::Member {
            email: Some("alice@example.test".to_owned()),
        },
        "GET",
        "/api/bots?messages=0",
        "",
    )
    .await;
    assert_eq!(status, 200);
    let alice_ids: Vec<&str> = alice_after["bots"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["id"].as_str())
        .collect();
    assert_eq!(
        alice_ids,
        vec!["b-missing", "b-null", "b-everyone", "b-people"]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn show_bot_matches_list_item_visibility_messages_error_order_and_immutability() {
    let (app, dir) = place();
    let (_, b_scout) = call(&app, "POST", "/api/bots", r#"{"name":"Scout"}"#).await;
    let (_, b_other) = call(&app, "POST", "/api/bots", r#"{"name":"Other"}"#).await;
    let (_, b_admin) = call(&app, "POST", "/api/bots", r#"{"name":"Hidden Admin"}"#).await;
    let (_, b_people) = call(&app, "POST", "/api/bots", r#"{"name":"People Only"}"#).await;
    let (_, b_sentinel) = call(&app, "POST", "/api/bots", r#"{"name":"Sentinel Vis"}"#).await;

    let scout_id = b_scout["bot"]["id"].as_str().unwrap().to_owned();
    let scout_thread = b_scout["bot"]["threadId"].as_str().unwrap().to_owned();
    let other_id = b_other["bot"]["id"].as_str().unwrap().to_owned();
    let other_thread = b_other["bot"]["threadId"].as_str().unwrap().to_owned();
    let admin_id = b_admin["bot"]["id"].as_str().unwrap().to_owned();
    let people_id = b_people["bot"]["id"].as_str().unwrap().to_owned();
    let sentinel_id = b_sentinel["bot"]["id"].as_str().unwrap().to_owned();

    // Seed distinct transcripts on Scout and Other (matching `threads-one-bot.test.ts`).
    {
        let mut store = app.store();
        for text in ["one", "two", "three"] {
            store
                .append_message(
                    &scout_thread,
                    crate::js::obj(json!({ "role": "user", "kind": "text", "text": text })),
                )
                .unwrap();
        }
        store
            .append_message(
                &other_thread,
                crate::js::obj(json!({ "role": "user", "kind": "text", "text": "elsewhere" })),
            )
            .unwrap();

        for bot in &mut store.bots {
            let id = bot.get("id").and_then(Value::as_str).unwrap_or("");
            if id == scout_id {
                bot.insert("visibility".into(), json!("everyone"));
                bot.insert("vpsAlias".into(), json!("scout-vps"));
            } else if id == other_id {
                bot.insert("visibility".into(), Value::Null);
                bot.insert("vpsAlias".into(), json!("other-vps"));
            }
        }
        store.save_bots().unwrap();
    }

    // 1) Unrestricted roster: member sees Scout & Other, keeps `visibility`, strips `vpsAlias`,
    //    and single-bot response equals list item exactly across `messages` variants.
    for viewer in [Viewer::All, Viewer::Member { email: None }] {
        for query in ["", "?messages=0", "?messages=2", "?messages=200"] {
            let (l_status, list) = call_as(
                &app,
                viewer.clone(),
                "GET",
                &format!("/api/bots{query}"),
                "",
            )
            .await;
            let (s_status, single) = call_as(
                &app,
                viewer.clone(),
                "GET",
                &format!("/api/bots/{scout_id}{query}"),
                "",
            )
            .await;
            assert_eq!(l_status, 200);
            assert_eq!(s_status, 200);
            let from_list = list["bots"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["id"] == scout_id)
                .unwrap();
            assert_eq!(&single["bot"], from_list, "{viewer:?} {query}");
        }
    }
    let (_, member_unrestricted) = call_as(
        &app,
        Viewer::Member { email: None },
        "GET",
        &format!("/api/bots/{scout_id}?messages=2"),
        "",
    )
    .await;
    let texts: Vec<&str> = member_unrestricted["bot"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["text"].as_str())
        .collect();
    assert_eq!(texts, vec!["two", "three"]);
    assert_eq!(member_unrestricted["bot"]["hasMore"], json!(true));
    assert_eq!(member_unrestricted["bot"]["visibility"], json!("everyone"));
    assert!(member_unrestricted["bot"].get("vpsAlias").is_none());

    // 2) Restrict admin/people/sentinel bots and persist to disk.
    {
        let mut store = app.store();
        for bot in &mut store.bots {
            let id = bot.get("id").and_then(Value::as_str).unwrap_or("");
            if id == admin_id {
                bot.insert("visibility".into(), json!("admins"));
                bot.insert("vpsAlias".into(), json!("admin-vps"));
            } else if id == people_id {
                bot.insert(
                    "visibility".into(),
                    json!({ "people": ["alice@example.test"] }),
                );
                bot.insert("vpsAlias".into(), json!("people-vps"));
            } else if id == sentinel_id {
                bot.insert("visibility".into(), json!({ "$undefined": true }));
                bot.insert("vpsAlias".into(), json!("sentinel-vps"));
            }
        }
        store.save_bots().unwrap();
    }

    let bots_before = std::fs::read(dir.join("bots.json")).unwrap();
    let db_before = std::fs::read(dir.join("messages.db")).unwrap();

    // Admin sees all bots (including hidden/sentinel), preserving raw visibility & vpsAlias.
    for id in [&scout_id, &admin_id, &people_id, &sentinel_id] {
        let (l_status, list) = call(&app, "GET", "/api/bots?messages=2", "").await;
        let (s_status, single) = call(&app, "GET", &format!("/api/bots/{id}?messages=2"), "").await;
        assert_eq!(l_status, 200);
        assert_eq!(s_status, 200);
        let from_list = list["bots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == *id)
            .unwrap();
        assert_eq!(&single["bot"], from_list, "admin {id}");
    }
    let (_, admin_sentinel) = call(
        &app,
        "GET",
        &format!("/api/bots/{sentinel_id}?messages=0"),
        "",
    )
    .await;
    assert_eq!(
        admin_sentinel["bot"]["visibility"],
        json!({ "$undefined": true })
    );
    assert_eq!(admin_sentinel["bot"]["vpsAlias"], json!("sentinel-vps"));

    // Anonymous member sees Scout (with BOTH visibility & vpsAlias stripped, matching list),
    // and gets 404 for hidden/people/sentinel/nonexistent bots.
    let (_, anon_list) = call_as(
        &app,
        Viewer::Member { email: None },
        "GET",
        "/api/bots?messages=2",
        "",
    )
    .await;
    let (status, anon_scout) = call_as(
        &app,
        Viewer::Member { email: None },
        "GET",
        &format!("/api/bots/{scout_id}?messages=2"),
        "",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        &anon_scout["bot"],
        anon_list["bots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == scout_id)
            .unwrap()
    );
    assert!(anon_scout["bot"].get("visibility").is_none());
    assert!(anon_scout["bot"].get("vpsAlias").is_none());

    // Named member (`alice@example.test`) sees `people_id` (matching list, narrowed) but gets
    // 404 on `admin_id` and `sentinel_id`.
    let alice = Viewer::Member {
        email: Some("alice@example.test".to_owned()),
    };
    let (_, alice_list) = call_as(&app, alice.clone(), "GET", "/api/bots?messages=0", "").await;
    let (status, alice_people) = call_as(
        &app,
        alice.clone(),
        "GET",
        &format!("/api/bots/{people_id}?messages=0"),
        "",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        &alice_people["bot"],
        alice_list["bots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == people_id)
            .unwrap()
    );
    assert!(alice_people["bot"].get("visibility").is_none());
    assert!(alice_people["bot"].get("vpsAlias").is_none());

    // Error order: missing or hidden bot returns 404 BEFORE `messages` validation (even when
    // `messages` is invalid); visible bot with invalid `messages` returns 400.
    for (viewer, path) in [
        (Viewer::All, "/api/bots/no-such-bot".to_owned()),
        (Viewer::All, "/api/bots/no-such-bot?messages=-1".to_owned()),
        (Viewer::All, "/api/bots/order?messages=abc".to_owned()),
        (
            Viewer::Member { email: None },
            format!("/api/bots/{admin_id}"),
        ),
        (
            Viewer::Member { email: None },
            format!("/api/bots/{admin_id}?messages=-1"),
        ),
        (
            Viewer::Member { email: None },
            format!("/api/bots/{people_id}?messages=abc"),
        ),
        (
            Viewer::Member { email: None },
            format!("/api/bots/{sentinel_id}?messages=-1"),
        ),
        (alice.clone(), format!("/api/bots/{admin_id}?messages=abc")),
        (
            alice.clone(),
            format!("/api/bots/{sentinel_id}?messages=-1"),
        ),
        (
            Viewer::Member { email: None },
            "/api/bots/no-such-bot?messages=-1".to_owned(),
        ),
    ] {
        assert_eq!(
            call_as(&app, viewer.clone(), "GET", &path, "").await,
            (404, json!({ "error": "no such bot" })),
            "{viewer:?} {path}"
        );
    }

    for (viewer, query) in [
        (Viewer::All, "?messages=-1"),
        (Viewer::All, "?messages=abc"),
        (Viewer::All, "?messages=1.5"),
        (Viewer::Member { email: None }, "?messages=-1"),
        (Viewer::Member { email: None }, "?messages=abc"),
        (Viewer::Member { email: None }, "?messages=1.5"),
    ] {
        assert_eq!(
            call_as(
                &app,
                viewer.clone(),
                "GET",
                &format!("/api/bots/{scout_id}{query}"),
                "",
            )
            .await,
            (
                400,
                json!({ "error": "messages must be a non-negative whole number" })
            ),
            "{viewer:?} {query}"
        );
    }

    // Store on disk is untouched by all single-bot and list reads.
    assert_eq!(std::fs::read(dir.join("bots.json")).unwrap(), bots_before);
    assert_eq!(std::fs::read(dir.join("messages.db")).unwrap(), db_before);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn notifications_filter_hidden_bot_threads_and_admin_only_spend_alerts() {
    let (app, dir) = place();
    let (_, b_pub) = call(&app, "POST", "/api/bots", r#"{"name":"Pub Notice"}"#).await;
    let (_, b_adm) = call(&app, "POST", "/api/bots", r#"{"name":"Adm Notice"}"#).await;
    let (_, b_people) = call(&app, "POST", "/api/bots", r#"{"name":"People Notice"}"#).await;
    let (_, b_marker) = call(&app, "POST", "/api/bots", r#"{"name":"Marker Notice"}"#).await;
    let pub_id = b_pub["bot"]["id"].as_str().unwrap().to_owned();
    let pub_thread = b_pub["bot"]["threadId"].as_str().unwrap().to_owned();
    let adm_id = b_adm["bot"]["id"].as_str().unwrap().to_owned();
    let adm_thread = b_adm["bot"]["threadId"].as_str().unwrap().to_owned();
    let people_id = b_people["bot"]["id"].as_str().unwrap().to_owned();
    let people_thread = b_people["bot"]["threadId"].as_str().unwrap().to_owned();
    let marker_id = b_marker["bot"]["id"].as_str().unwrap().to_owned();
    let marker_thread = b_marker["bot"]["threadId"].as_str().unwrap().to_owned();

    let (_, adm_side) = call(
        &app,
        "POST",
        &format!("/api/bots/{adm_id}/tasks"),
        r#"{"title":"Hidden Side","select":false}"#,
    )
    .await;
    let adm_side_thread = adm_side["task"]["threadId"].as_str().unwrap().to_owned();

    {
        let mut store = app.store();
        for bot in &mut store.bots {
            match get_str(bot, "id") {
                Some(id) if id == pub_id => {
                    bot.insert("visibility".into(), json!("everyone"));
                }
                Some(id) if id == adm_id => {
                    bot.insert("visibility".into(), json!("admins"));
                }
                Some(id) if id == people_id => {
                    bot.insert(
                        "visibility".into(),
                        json!({ "people": ["ada@example.test"] }),
                    );
                }
                Some(id) if id == marker_id => {
                    bot.insert("visibility".into(), json!({ "$undefined": true }));
                }
                _ => {}
            }
        }
        store.save_bots().unwrap();

        for entry in [
            json!({ "kind": "done", "botId": pub_id, "botName": "Pub Notice", "threadId": pub_thread, "title": "pub-done", "body": "ok" }),
            json!({ "kind": "spend", "botId": pub_id, "botName": "Pub Notice", "threadId": pub_thread, "title": "pub-spend", "body": "$12 of $20" }),
            json!({ "kind": "spend", "botId": "", "botName": "", "threadId": "", "title": "workspace-spend", "body": "$18 of $20" }),
            json!({ "kind": "incident", "botId": "", "botName": "", "threadId": "", "title": "workspace-info", "body": "notice" }),
            json!({ "kind": "done", "botId": "deleted-bot", "botName": "Gone", "threadId": "orphan-thread", "title": "orphan-done", "body": "leftover" }),
            json!({ "kind": "done", "botId": adm_id, "botName": "Adm Notice", "threadId": adm_thread, "title": "adm-done", "body": "secret" }),
            json!({ "kind": "done", "botId": adm_id, "botName": "Adm Notice", "threadId": adm_side_thread, "title": "adm-side-done", "body": "secret side" }),
            json!({ "kind": "done", "botId": people_id, "botName": "People Notice", "threadId": people_thread, "title": "people-done", "body": "hr" }),
            json!({ "kind": "done", "botId": marker_id, "botName": "Marker Notice", "threadId": marker_thread, "title": "marker-done", "body": "sentinel" }),
        ] {
            store.log_notification(&crate::js::obj(entry));
        }
    }
    let bots_before = std::fs::read(dir.join("bots.json")).unwrap();
    let db_before = std::fs::read(dir.join("messages.db")).unwrap();

    let titles = |body: &Value| -> Vec<String> {
        let mut list: Vec<String> = body["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["title"].as_str().unwrap().to_owned())
            .collect();
        list.sort();
        list
    };

    // Owner / paired admin (`Viewer::All`, `is_admin = true`) sees all 9 notifications.
    let (st, admin_body) =
        call_as_admin(&app, Viewer::All, true, "GET", "/api/notifications", "").await;
    assert_eq!(st, 200);
    assert_eq!(titles(&admin_body).len(), 9);

    // Service loopback (`Viewer::All`, `is_admin = false`) sees all bot threads, NO spend alerts.
    let (st, svc_body) =
        call_as_admin(&app, Viewer::All, false, "GET", "/api/notifications", "").await;
    assert_eq!(st, 200);
    assert_eq!(
        titles(&svc_body),
        vec![
            "adm-done",
            "adm-side-done",
            "marker-done",
            "orphan-done",
            "people-done",
            "pub-done",
            "workspace-info",
        ]
    );

    // Anonymous paired client (`is_admin = false`) hides hidden bots AND spend alerts, while
    // preserving public, workspace non-spend (`""`), and orphaned personal-server rows.
    let (st, anon_body) = call_as_admin(
        &app,
        Viewer::Member { email: None },
        false,
        "GET",
        "/api/notifications",
        "",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        titles(&anon_body),
        vec!["orphan-done", "pub-done", "workspace-info"]
    );

    // Named paired client (`ada@example.test`) also sees `people-done`, still hides `adm-*`,
    // `marker-done`, and all `spend` alerts.
    let (st, ada_body) = call_as_admin(
        &app,
        Viewer::Member {
            email: Some("ada@example.test".to_owned()),
        },
        false,
        "GET",
        "/api/notifications",
        "",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        titles(&ada_body),
        vec!["orphan-done", "people-done", "pub-done", "workspace-info"]
    );

    assert_eq!(std::fs::read(dir.join("bots.json")).unwrap(), bots_before);
    assert_eq!(std::fs::read(dir.join("messages.db")).unwrap(), db_before);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn list_bots_tail_and_open_match_held_tail_visibility_and_error_order() {
    let (app, dir) = place();
    let (_, b1) = call(&app, "POST", "/api/bots", r#"{"name":"Open Bot"}"#).await;
    let (_, b2) = call(&app, "POST", "/api/bots", r#"{"name":"Tailed Bot"}"#).await;
    let (_, b_hid) = call(&app, "POST", "/api/bots", r#"{"name":"Hidden Bot"}"#).await;
    let id1 = b1["bot"]["id"].as_str().unwrap().to_owned();
    let t1 = b1["bot"]["threadId"].as_str().unwrap().to_owned();
    let id2 = b2["bot"]["id"].as_str().unwrap().to_owned();
    let t2 = b2["bot"]["threadId"].as_str().unwrap().to_owned();
    let id_hid = b_hid["bot"]["id"].as_str().unwrap().to_owned();
    let t_hid = b_hid["bot"]["threadId"].as_str().unwrap().to_owned();

    {
        let mut store = app.store();
        for bot in &mut store.bots {
            if get_str(bot, "id") == Some(id_hid.as_str()) {
                bot.insert("visibility".into(), json!("admins"));
            }
        }
        store.save_bots().unwrap();
        for tid in [&t1, &t2, &t_hid] {
            for i in 0..30 {
                let msg = if i % 10 == 0 {
                    json!({ "role": "user", "kind": "text", "text": format!("ask {i}") })
                } else {
                    json!({ "role": "bot", "kind": "text", "text": format!("reply {i}") })
                };
                store.append_message(tid, crate::js::obj(msg)).unwrap();
            }
        }
    }
    let bots_before = std::fs::read(dir.join("bots.json")).unwrap();
    let db_before = std::fs::read(dir.join("messages.db")).unwrap();

    let (_, full_admin) = call(&app, "GET", "/api/bots?messages=200", "").await;
    let (st, tailed_admin) = call(
        &app,
        "GET",
        &format!("/api/bots?messages=200&tail=5&open={id1},{id_hid}"),
        "",
    )
    .await;
    assert_eq!(st, 200);
    let find = |body: &Value, id: &str| {
        body["bots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == id)
            .cloned()
    };
    // Open bots keep full page; non-open bot gets a shorter heldTail back to `ask 20` (index 21 with greeting) + hasMore: true.
    assert_eq!(find(&tailed_admin, &id1), find(&full_admin, &id1));
    assert_eq!(find(&tailed_admin, &id_hid), find(&full_admin, &id_hid));
    let t2_full = find(&full_admin, &id2).unwrap();
    let t2_tailed = find(&tailed_admin, &id2).unwrap();
    assert!(
        t2_tailed["messages"].as_array().unwrap().len()
            < t2_full["messages"].as_array().unwrap().len()
    );
    assert_eq!(t2_tailed["hasMore"], json!(true));
    assert_eq!(t2_tailed["messages"][0]["text"], json!("ask 20"));

    // Client requesting `open=<hidden>,<id1>` still omits hidden bot completely, opens `id1`, tails `id2`.
    let (st, tailed_client) = call_as(
        &app,
        Viewer::Member { email: None },
        "GET",
        &format!("/api/bots?messages=200&tail=5&open={id_hid},{id1}"),
        "",
    )
    .await;
    assert_eq!(st, 200);
    assert!(find(&tailed_client, &id_hid).is_none());
    assert_eq!(
        find(&tailed_client, &id1).unwrap()["messages"],
        find(&full_admin, &id1).unwrap()["messages"]
    );
    assert_eq!(
        find(&tailed_client, &id2).unwrap()["messages"],
        t2_tailed["messages"]
    );

    // `tail >= messages` and `tail` without `messages` match plain requests.
    assert_eq!(
        call(&app, "GET", "/api/bots?messages=200&tail=500", "").await,
        (200, full_admin)
    );
    let (_, plain) = call(&app, "GET", "/api/bots", "").await;
    assert_eq!(
        call(&app, "GET", "/api/bots?tail=5", "").await,
        (200, plain.clone())
    );
    assert_eq!(
        call(&app, "GET", &format!("/api/bots?open={id1}"), "").await,
        (200, plain)
    );

    // Error precedence: invalid `messages` 400 beats invalid `tail` 400.
    assert_eq!(
        call(&app, "GET", "/api/bots?messages=abc&tail=-1", "").await,
        (
            400,
            json!({ "error": "messages must be a non-negative whole number" })
        )
    );
    for bad_tail in ["-1", "1.5", "abc"] {
        assert_eq!(
            call_as(
                &app,
                Viewer::Member { email: None },
                "GET",
                &format!("/api/bots?messages=200&tail={bad_tail}"),
                "",
            )
            .await,
            (
                400,
                json!({ "error": "tail must be a non-negative whole number" })
            )
        );
    }

    assert_eq!(std::fs::read(dir.join("bots.json")).unwrap(), bots_before);
    assert_eq!(std::fs::read(dir.join("messages.db")).unwrap(), db_before);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn events_stream_filters_hidden_bots_transitions_replay_admin_only_and_revocation() {
    use futures_util::{Stream, StreamExt};
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = std::env::temp_dir().join(format!("orb-events-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("folder");
    std::fs::write(
        dir.join("config.json"),
        r#"{"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
    )
    .expect("config.json");
    let env = HashMap::from([
        ("TZ".to_owned(), "UTC".to_owned()),
        ("OMB_SSE_HEARTBEAT_MS".to_owned(), "50".to_owned()),
    ]);
    let app = App::open(Settings::load(&dir, &env).expect("settings")).expect("app");

    let (_, b_pub) = call(&app, "POST", "/api/bots", r#"{"name":"Visible Bot"}"#).await;
    let (_, b_hid) = call(&app, "POST", "/api/bots", r#"{"name":"Secret Bot"}"#).await;
    let pub_id = b_pub["bot"]["id"].as_str().unwrap().to_owned();
    let pub_thread = b_pub["bot"]["threadId"].as_str().unwrap().to_owned();
    let hid_id = b_hid["bot"]["id"].as_str().unwrap().to_owned();
    let hid_thread = b_hid["bot"]["threadId"].as_str().unwrap().to_owned();

    // Seed `visibility` and `vpsAlias` on bots (PATCH `visibility` is not ported yet).
    {
        let mut store = app.store();
        for bot in &mut store.bots {
            let id = bot.get("id").and_then(Value::as_str).unwrap_or("");
            if id == pub_id {
                bot.insert("visibility".into(), json!("everyone"));
                bot.insert("vpsAlias".into(), json!("pub-vps"));
            } else if id == hid_id {
                bot.insert("visibility".into(), json!("admins"));
                bot.insert("vpsAlias".into(), json!("secret-vps"));
            }
        }
    }

    let open_stream =
        |viewer: Viewer,
         is_admin: bool,
         query: &str,
         last_event_id: Option<String>,
         session_id: Option<String>,
         session_live: Option<Arc<dyn Fn() -> bool + Send + Sync>>| {
            let app = Arc::clone(&app);
            let query = query.to_owned();
            async move {
                match app
                    .handle(Incoming {
                        method: "GET",
                        path: "/api/events",
                        query: &query,
                        last_event_id,
                        viewer,
                        is_admin,
                        is_paired_session: !is_admin,
                        companion: false,
                        actor_key: None,
                        sender: None,
                        session_id,
                        session_live,
                        authorization: None,
                        content_type: None,
                        content_length: None,
                        range: None,
                        if_none_match: None,
                        companion_device: None,
                        has_origin: false,
                        is_same_origin: true,
                        is_service: false,
                        companion_device_header: None,
                        computer_secret: None,
                        body: &[],
                        body_too_large: false,
                    })
                    .await
                {
                    Answer::Events(stream) => stream,
                    _ => panic!("expected Answer::Events"),
                }
            }
        };

    let drain_now = |stream: &mut EventStream| -> Vec<String> {
        let mut out = Vec::new();
        let waker = futures_util::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        while let std::task::Poll::Ready(Some(frame)) = Pin::new(&mut *stream).poll_next(&mut cx) {
            if !frame.starts_with(": keepalive") {
                out.push(frame.to_string());
            }
        }
        out
    };

    use std::pin::Pin;
    let mut admin_stream = open_stream(
        Viewer::All,
        true,
        "ticket=t1",
        None,
        Some("sess-admin".to_owned()),
        None,
    )
    .await;
    let mut member_stream = open_stream(
        Viewer::Member { email: None },
        false,
        "ticket=t2&frames=thread",
        None,
        Some("sess-client".to_owned()),
        None,
    )
    .await;

    let admin_hello = drain_now(&mut admin_stream);
    let member_hello = drain_now(&mut member_stream);
    assert_eq!(admin_hello.len(), 1);
    assert_eq!(member_hello.len(), 1);
    let cursor =
        serde_json::from_str::<Value>(member_hello[0].strip_prefix("data: ").unwrap().trim())
            .unwrap()["cursor"]
            .as_str()
            .unwrap()
            .to_owned();

    // 1) Hidden bot message/runtime/notify/task frames reach admin only, NEVER member.
    {
        let mut store = app.store();
        let msg = crate::js::obj(json!({
            "id": "m-secret", "at": 1, "parentId": null, "role": "user",
            "kind": "text", "text": "TOP_SECRET_LINE"
        }));
        store.append_message(&hid_thread, msg).unwrap();
        store.broadcast(json!({
            "kind": "runtime",
            "event": { "type": "content.delta", "threadId": hid_thread, "text": "TOP_SECRET_DELTA" }
        }));
        store.broadcast(json!({
            "kind": "notify",
            "notification": { "id": "n-hid", "botId": hid_id, "threadId": hid_thread, "body": "TOP_SECRET_NOTICE" }
        }));
        store.broadcast_admin_only(json!({
            "kind": "notify",
            "notification": { "id": "n-spend", "kind": "spend", "botId": pub_id, "threadId": pub_thread, "body": "$12 spent" }
        }));
        // Visible bot message & patch reach both, with `visibility` & `vpsAlias` stripped for member.
        let pub_msg = crate::js::obj(json!({
            "id": "m-pub", "at": 2, "parentId": null, "role": "user",
            "kind": "text", "text": "PUBLIC_LINE"
        }));
        store.append_message(&pub_thread, pub_msg).unwrap();
        let mut patch = crate::js::Obj::new();
        patch.insert("color".into(), json!("teal"));
        store.patch_bot(&pub_id, &patch).unwrap();
    }

    let admin_frames = drain_now(&mut admin_stream);
    let member_frames = drain_now(&mut member_stream);
    let admin_joined = admin_frames.join("");
    let member_joined = member_frames.join("");
    assert!(admin_joined.contains("TOP_SECRET_LINE"));
    assert!(admin_joined.contains("TOP_SECRET_DELTA"));
    assert!(admin_joined.contains("TOP_SECRET_NOTICE"));
    assert!(admin_joined.contains("$12 spent"));
    assert!(admin_joined.contains("pub-vps"));
    assert!(!member_joined.contains(&hid_id));
    assert!(!member_joined.contains("Secret Bot"));
    assert!(!member_joined.contains("TOP_SECRET"));
    assert!(!member_joined.contains("$12 spent"));
    assert!(!member_joined.contains("pub-vps"));
    assert!(!member_joined.contains("\"visibility\""));
    assert!(member_joined.contains("PUBLIC_LINE"));

    // 2) Replay (`?since=`) filters hidden bots and `adminOnly` for member, keeps them for admin.
    let mut admin_replay = open_stream(
        Viewer::All,
        true,
        &format!("since={cursor}"),
        None,
        None,
        None,
    )
    .await;
    let mut member_replay = open_stream(
        Viewer::Member { email: None },
        false,
        "",
        Some(cursor.clone()),
        None,
        None,
    )
    .await;
    let admin_rep = drain_now(&mut admin_replay).join("");
    let member_rep = drain_now(&mut member_replay).join("");
    assert!(admin_rep.contains("\"resumed\":true"));
    assert!(admin_rep.contains("TOP_SECRET_LINE"));
    assert!(admin_rep.contains("$12 spent"));
    assert!(member_rep.contains("\"resumed\":true"));
    assert!(member_rep.contains("PUBLIC_LINE"));
    assert!(!member_rep.contains(&hid_id));
    assert!(!member_rep.contains("TOP_SECRET"));
    assert!(!member_rep.contains("$12 spent"));
    drop(admin_replay);
    drop(member_replay);

    // 3) Visible -> hidden transition withdraws ONCE via `bot.deleted`, then silent;
    //    hidden -> visible transition merges `freshBot` (carrying `messages` + `activeLeafId`).
    {
        let mut store = app.store();
        store
            .bots
            .iter_mut()
            .find(|b| b.get("id").and_then(Value::as_str) == Some(pub_id.as_str()))
            .unwrap()
            .insert("visibility".into(), json!("admins"));
        let mut patch = crate::js::Obj::new();
        patch.insert("color".into(), json!("blue"));
        store.patch_bot(&pub_id, &patch).unwrap();
        let mut patch2 = crate::js::Obj::new();
        patch2.insert("color".into(), json!("coral"));
        store.patch_bot(&pub_id, &patch2).unwrap();
    }
    let withdraw_frames = drain_now(&mut member_stream);
    assert_eq!(withdraw_frames.len(), 1, "expected exactly one bot.deleted");
    assert!(withdraw_frames[0].contains("\"kind\":\"bot.deleted\""));
    assert!(withdraw_frames[0].contains(&pub_id));

    {
        let mut store = app.store();
        store
            .bots
            .iter_mut()
            .find(|b| b.get("id").and_then(Value::as_str) == Some(pub_id.as_str()))
            .unwrap()
            .insert("visibility".into(), json!("everyone"));
        let mut patch = crate::js::Obj::new();
        patch.insert("color".into(), json!("green"));
        store.patch_bot(&pub_id, &patch).unwrap();
    }
    let reappear_frames = drain_now(&mut member_stream);
    assert_eq!(reappear_frames.len(), 1);
    assert!(reappear_frames[0].contains("\"kind\":\"bot\""));
    assert!(reappear_frames[0].contains("PUBLIC_LINE"));
    assert!(reappear_frames[0].contains("\"activeLeafId\""));
    assert!(!reappear_frames[0].contains("pub-vps"));
    assert!(!reappear_frames[0].contains("\"visibility\""));

    // 4) `audience_changed` closes open member streams and forces `resumed: false` for older cursors.
    app.hub.audience_changed();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), member_stream.next())
            .await
            .expect("closed promptly")
            .is_none()
    );
    let mut post_change = open_stream(
        Viewer::Member { email: None },
        false,
        &format!("since={cursor}"),
        None,
        None,
        None,
    )
    .await;
    let post_hello = drain_now(&mut post_change);
    assert!(post_hello[0].contains("\"resumed\":false"));
    drop(post_change);

    // 5) Revoking a session closes its stream immediately (`close_session`).
    let _ = drain_now(&mut admin_stream);
    app.hub.close_session("sess-admin");
    let closed = tokio::time::timeout(std::time::Duration::from_millis(200), async {
        while admin_stream.next().await.is_some() {}
    })
    .await;
    assert!(closed.is_ok(), "revoked stream closed promptly");

    // 6) Heartbeat (`OMB_SSE_HEARTBEAT_MS=50`) emits ping while live and ends stream when `live()` turns false.
    let is_live = Arc::new(AtomicBool::new(true));
    let live_check = Arc::clone(&is_live);
    let mut hb_stream = open_stream(
        Viewer::Member { email: None },
        false,
        "ticket=hb",
        None,
        Some("sess-hb".to_owned()),
        Some(Arc::new(move || live_check.load(Ordering::SeqCst))),
    )
    .await;
    let _ = hb_stream.next().await; // hello
    let ping = tokio::time::timeout(std::time::Duration::from_millis(300), hb_stream.next())
        .await
        .expect("heartbeat ping arrived")
        .expect("ping frame");
    assert_eq!(ping.as_ref(), openmausbot_runtime::hub::HEARTBEAT_FRAME);
    is_live.store(false, Ordering::SeqCst);
    let ended = tokio::time::timeout(std::time::Duration::from_millis(300), async {
        while let Some(frame) = hb_stream.next().await {
            if !frame.starts_with(": keepalive") {
                break;
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "stream ended when live() became false");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn notification_reads_respect_hidden_bots_spend_alerts_and_missing_id_parity() {
    let (app, dir) = place();
    let (_, pub_res) = call(&app, "POST", "/api/bots", r#"{"name":"Public Notice"}"#).await;
    let (_, adm_res) = call(&app, "POST", "/api/bots", r#"{"name":"Admin Notice"}"#).await;
    let (_, ppl_res) = call(&app, "POST", "/api/bots", r#"{"name":"People Notice"}"#).await;
    let pub_id = pub_res["bot"]["id"].as_str().unwrap().to_owned();
    let pub_thread = pub_res["bot"]["threadId"].as_str().unwrap().to_owned();
    let adm_id = adm_res["bot"]["id"].as_str().unwrap().to_owned();
    let adm_thread = adm_res["bot"]["threadId"].as_str().unwrap().to_owned();
    let ppl_id = ppl_res["bot"]["id"].as_str().unwrap().to_owned();
    let ppl_thread = ppl_res["bot"]["threadId"].as_str().unwrap().to_owned();

    let mut ids_by_title = std::collections::HashMap::<String, String>::new();
    {
        let mut store = app.store();
        for (id, vis) in [
            (pub_id.as_str(), json!("everyone")),
            (adm_id.as_str(), json!("admins")),
            (ppl_id.as_str(), json!({ "people": ["ada@example.test"] })),
        ] {
            store
                .bots
                .iter_mut()
                .find(|b| b.get("id").and_then(Value::as_str) == Some(id))
                .unwrap()
                .insert("visibility".into(), vis);
        }
        store.save_bots().unwrap();

        for entry in [
            json!({ "at": 1001, "kind": "done", "botId": pub_id, "botName": "Public Notice", "threadId": pub_thread, "title": "pub-1", "body": "ok", "read": false }),
            json!({ "at": 1002, "kind": "done", "botId": pub_id, "botName": "Public Notice", "threadId": pub_thread, "title": "pub-2", "body": "ok", "read": false }),
            json!({ "at": 1003, "kind": "done", "botId": adm_id, "botName": "Admin Notice", "threadId": adm_thread, "title": "adm", "body": "secret", "read": false }),
            json!({ "at": 1004, "kind": "done", "botId": ppl_id, "botName": "People Notice", "threadId": ppl_thread, "title": "ppl", "body": "ada-only", "read": false }),
            json!({ "at": 1005, "kind": "spend", "botId": pub_id, "botName": "Public Notice", "threadId": pub_thread, "title": "spend", "body": "$100", "read": false }),
            json!({ "at": 1006, "kind": "info", "botId": "", "botName": "", "threadId": "", "title": "ws", "body": "all", "read": false }),
            json!({ "at": 1007, "kind": "done", "botId": "deleted-bot", "botName": "Gone", "threadId": "deleted-thread", "title": "orphan", "body": "gone", "read": false }),
        ] {
            let logged = store.log_notification(&crate::js::obj(entry));
            let title = logged["title"].as_str().unwrap().to_owned();
            let id = logged["id"].as_str().unwrap().to_owned();
            ids_by_title.insert(title, id);
        }
    }

    let unread_titles = |app: &Arc<App>| -> Vec<String> {
        let mut titles: Vec<String> = app
            .store()
            .recent_notifications()
            .unwrap()
            .into_iter()
            .filter(|row| row["read"] == Value::Bool(false))
            .map(|row| row["title"].as_str().unwrap().to_owned())
            .collect();
        titles.sort();
        titles
    };

    let seq_before = app.hub.last_seq();

    // 1) Anonymous client cannot read hidden bot, people-only bot, or spend notifications:
    //    each returns the exact same 404 body as a missing id and leaves DB unread.
    let (st_missing, missing_body) = call_as_admin(
        &app,
        Viewer::Member { email: None },
        false,
        "POST",
        "/api/notifications/does-not-exist/read",
        "",
    )
    .await;
    assert_eq!(st_missing, 404);
    assert_eq!(
        missing_body,
        json!({ "error": "no such notification", "errorKey": "serverError.notification.missing" })
    );
    for title in ["adm", "ppl", "spend"] {
        let hidden_id = &ids_by_title[title];
        let (st, body) = call_as_admin(
            &app,
            Viewer::Member { email: None },
            false,
            "POST",
            &format!("/api/notifications/{hidden_id}/read"),
            "",
        )
        .await;
        assert_eq!(st, 404, "{title}");
        assert_eq!(body, missing_body, "{title}");
    }
    assert_eq!(
        unread_titles(&app),
        vec!["adm", "orphan", "ppl", "pub-1", "pub-2", "spend", "ws"]
    );

    // 2) Anonymous client marks one visible notice read, then calls read-all:
    //    only visible + workspace + orphan notices become read; hidden & spend stay unread.
    let pub_1_id = &ids_by_title["pub-1"];
    let (st, body) = call_as_admin(
        &app,
        Viewer::Member { email: None },
        false,
        "POST",
        &format!("/api/notifications/{pub_1_id}/read"),
        "",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body, json!({ "ok": true }));
    assert_eq!(
        unread_titles(&app),
        vec!["adm", "orphan", "ppl", "pub-2", "spend", "ws"]
    );

    let (st, body) = call_as_admin(
        &app,
        Viewer::Member { email: None },
        false,
        "POST",
        "/api/notifications/read-all",
        "",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body, json!({ "ok": true }));
    assert_eq!(unread_titles(&app), vec!["adm", "ppl", "spend"]);

    // 3) Named client (ada@example.test) read-all marks ppl read, leaves adm & spend unread.
    let (st, body) = call_as_admin(
        &app,
        Viewer::Member {
            email: Some("ada@example.test".to_owned()),
        },
        false,
        "POST",
        "/api/notifications/read-all",
        "",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body, json!({ "ok": true }));
    assert_eq!(unread_titles(&app), vec!["adm", "spend"]);

    // 4) Service loopback (`Viewer::All`, `is_admin = false`) cannot mark spend read, can mark adm read.
    let spend_id = &ids_by_title["spend"];
    let (st, body) = call_as_admin(
        &app,
        Viewer::All,
        false,
        "POST",
        &format!("/api/notifications/{spend_id}/read"),
        "",
    )
    .await;
    assert_eq!(st, 404);
    assert_eq!(body, missing_body);
    let (st, _) = call_as_admin(
        &app,
        Viewer::All,
        false,
        "POST",
        "/api/notifications/read-all",
        "",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(unread_titles(&app), vec!["spend"]);

    // 5) Admin/owner marks spend read (and non-`[\w-]+` id returns `404 no route` via table rule).
    let (st, body) = call_as_admin(
        &app,
        Viewer::All,
        true,
        "POST",
        &format!("/api/notifications/{spend_id}/read"),
        "",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body, json!({ "ok": true }));
    assert!(unread_titles(&app).is_empty());

    let no_route = app
        .handle(Incoming {
            method: "POST",
            path: "/api/notifications/bad.id/read",
            query: "",
            last_event_id: None,
            viewer: Viewer::All,
            is_admin: true,
            is_paired_session: false,
            companion: false,
            actor_key: None,
            sender: None,
            session_id: None,
            session_live: None,
            authorization: None,
            content_type: None,
            content_length: None,
            range: None,
            if_none_match: None,
            companion_device: None,
            has_origin: false,
            is_same_origin: true,
            is_service: false,
            companion_device_header: None,
            computer_secret: None,
            body: b"",
            body_too_large: false,
        })
        .await;
    match no_route {
        Answer::Json(status, raw) => {
            assert_eq!(status, 404);
            assert_eq!(
                serde_json::from_str::<Value>(&raw).unwrap(),
                json!({ "error": "no route: POST /api/notifications/bad.id/read" })
            );
        }
        _ => panic!("expected 404 no route JSON answer for malformed notification id"),
    }
    assert_eq!(
        app.hub.last_seq(),
        seq_before,
        "notification read routes must not broadcast SSE frames"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn paired_bot_writes_visibility_patch_and_live_sse_transitions_match_original() {
    use futures_util::Stream;
    use std::pin::Pin;

    let (app, dir) = place();
    let pub_bot = call(&app, "POST", "/api/bots", r#"{"name":"PublicBot"}"#)
        .await
        .1["bot"]
        .clone();
    let pub_id = pub_bot["id"].as_str().unwrap().to_owned();
    let hidden_bot = call(&app, "POST", "/api/bots", r#"{"name":"HiddenBot"}"#)
        .await
        .1["bot"]
        .clone();
    let hidden_id = hidden_bot["id"].as_str().unwrap().to_owned();

    // Give `pub_bot` a vpsAlias + section and restrict `hidden_bot` to admins.
    std::fs::write(
        dir.join("section-contexts.json"),
        r#"{"version":1,"sections":["PubDept","SecDept"],"contexts":{}}"#,
    )
    .unwrap();
    {
        let mut store = app.store();
        let pub_idx = store.bots.iter().position(|b| b["id"] == pub_id).unwrap();
        store.bots[pub_idx].insert("vpsAlias".into(), json!("pub-vps"));
        store.bots[pub_idx].insert("section".into(), json!("PubDept"));
        store.bots[pub_idx].insert("visibility".into(), json!("everyone"));
        let hid_idx = store
            .bots
            .iter()
            .position(|b| b["id"] == hidden_id)
            .unwrap();
        store.bots[hid_idx].insert("section".into(), json!("SecDept"));
        store.bots[hid_idx].insert("visibility".into(), json!("admins"));
    }

    let member = Viewer::Member { email: None };

    // 1) POST /api/bots: client gets 403 (even on unported field), invalid body still 400.
    let (st, body) = call_as(&app, member.clone(), "POST", "/api/bots", "[]").await;
    assert_eq!(st, 400);
    assert_eq!(body["error"], json!("bot must be a JSON object"));
    let (st, body) = call_as(
        &app,
        member.clone(),
        "POST",
        "/api/bots",
        r#"{"name":"Denied","soul":"not-ported"}"#,
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(
        body["error"],
        json!("forbidden: this session lacks the admin scope")
    );

    // 2) PATCH /api/bots/{id}:
    //    - Hidden bot -> gate 404 before body parsing / permission checks.
    let (st, body) = call_as(
        &app,
        member.clone(),
        "PATCH",
        &format!("/api/bots/{hidden_id}"),
        r#"{"visibility":"everyone"}"#,
    )
    .await;
    assert_eq!(st, 404);
    assert_eq!(body["error"], json!("no such bot"));

    //    - Visible bot + forbidden field -> 403 before 501.
    let (st, body) = call_as(
        &app,
        member.clone(),
        "PATCH",
        &format!("/api/bots/{pub_id}"),
        r#"{"modelSelection":{"instanceId":"claude","model":"x"}}"#,
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(
        body["error"],
        json!(
            "forbidden: this session may change how a bot looks, not \"modelSelection\" (needs the admin scope)"
        )
    );
    let (st, body) = call_as(
        &app,
        member.clone(),
        "PATCH",
        &format!("/api/bots/{pub_id}"),
        r#"{"visibility":"admins"}"#,
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(
        body["error"],
        json!(
            "forbidden: this session may change how a bot looks, not \"visibility\" (needs the admin scope)"
        )
    );

    //    - Visible bot + allowed look field -> 200 and narrowed by member_bot.
    let (st, body) = call_as(
        &app,
        member.clone(),
        "PATCH",
        &format!("/api/bots/{pub_id}"),
        r#"{"color":"teal","pinned":true}"#,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body["bot"]["color"], json!("teal"));
    assert_eq!(body["bot"]["pinned"], json!(true));
    assert!(body["bot"].get("vpsAlias").is_none());
    assert!(body["bot"].get("visibility").is_none());

    // 3) DELETE /api/bots/{id}: hidden -> 404; visible/missing -> 403 for client.
    let (st, body) = call_as(
        &app,
        member.clone(),
        "DELETE",
        &format!("/api/bots/{hidden_id}"),
        "",
    )
    .await;
    assert_eq!(st, 404);
    assert_eq!(body["error"], json!("no such bot"));
    let (st, body) = call_as(
        &app,
        member.clone(),
        "DELETE",
        &format!("/api/bots/{pub_id}"),
        "",
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(
        body["error"],
        json!("forbidden: this session lacks the admin scope")
    );

    // 4) Admin PATCH visibility validation + live SSE transition (hide -> close -> resume false -> reopen).
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("/api/bots/{pub_id}"),
        r#"{"visibility":"bogus"}"#,
    )
    .await;
    assert_eq!(st, 400);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("visibility must be")
    );

    let open_stream = |viewer: Viewer, is_admin: bool, query: &str| {
        let app = Arc::clone(&app);
        let query = query.to_owned();
        async move {
            match app
                .handle(Incoming {
                    method: "GET",
                    path: "/api/events",
                    query: &query,
                    last_event_id: None,
                    viewer,
                    is_admin,
                    is_paired_session: true,
                    companion: false,
                    actor_key: None,
                    sender: None,
                    session_id: None,
                    session_live: None,
                    authorization: None,
                    content_type: None,
                    content_length: None,
                    range: None,
                    if_none_match: None,
                    companion_device: None,
                    has_origin: false,
                    is_same_origin: true,
                    is_service: false,
                    companion_device_header: None,
                    computer_secret: None,
                    body: &[],
                    body_too_large: false,
                })
                .await
            {
                Answer::Events(stream) => stream,
                _ => panic!("expected Answer::Events"),
            }
        }
    };
    let drain_now = |stream: &mut EventStream| -> (Vec<String>, bool) {
        let mut out = Vec::new();
        let mut ended = false;
        let waker = futures_util::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        loop {
            match Pin::new(&mut *stream).poll_next(&mut cx) {
                std::task::Poll::Ready(Some(frame)) => {
                    if !frame.starts_with(": keepalive") {
                        out.push(frame.to_string());
                    }
                }
                std::task::Poll::Ready(None) => {
                    ended = true;
                    break;
                }
                std::task::Poll::Pending => break,
            }
        }
        (out, ended)
    };

    let mut admin_stream = open_stream(Viewer::All, true, "").await;
    let mut client_stream = open_stream(member.clone(), false, "").await;
    let _ = drain_now(&mut admin_stream);
    let (client_init, client_ended) = drain_now(&mut client_stream);
    assert!(!client_ended);
    let client_cursor = serde_json::from_str::<Value>(
        client_init[0]
            .lines()
            .find(|l| l.starts_with("data: "))
            .unwrap()
            .strip_prefix("data: ")
            .unwrap(),
    )
    .unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();

    // Hide `pub_bot` -> member receives bot.deleted + narrowed sections, then stream closes!
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("/api/bots/{pub_id}"),
        r#"{"visibility":"admins"}"#,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body["bot"]["visibility"], json!("admins"));
    let (admin_frames, admin_ended) = drain_now(&mut admin_stream);
    assert!(
        !admin_ended,
        "admin stream stays open across audience_changed"
    );
    assert!(
        admin_frames
            .iter()
            .any(|f| f.contains("\"kind\":\"bot\"") && f.contains("\"visibility\":\"admins\""))
    );
    assert!(
        admin_frames
            .iter()
            .any(|f| f.contains("\"kind\":\"sections\""))
    );

    let (client_frames, client_ended) = drain_now(&mut client_stream);
    assert!(client_ended, "member stream closes on audience_changed");
    assert!(
        client_frames
            .iter()
            .any(|f| f.contains("\"kind\":\"bot.deleted\"") && f.contains(&pub_id))
    );
    assert!(
        client_frames
            .iter()
            .any(|f| f.contains("\"kind\":\"sections\"") && f.contains("\"sections\":[]"))
    );

    // Reconnect with pre-change cursor -> resumed: false.
    let mut client_reopen_stream =
        open_stream(member.clone(), false, &format!("since={client_cursor}")).await;
    let (hello_frames, ended) = drain_now(&mut client_reopen_stream);
    assert!(!ended);
    assert_eq!(hello_frames.len(), 1);
    assert!(hello_frames[0].contains("\"resumed\":false"));

    // Re-open `pub_bot` via `visibility: null` -> stored as `"everyone"`, member gets fresh bot + sections + closes.
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("/api/bots/{pub_id}"),
        r#"{"visibility":null}"#,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body["bot"]["visibility"], json!("everyone"));
    let (reopen_frames, reopen_ended) = drain_now(&mut client_reopen_stream);
    assert!(reopen_ended);
    assert!(reopen_frames.iter().any(|f| f.contains("\"kind\":\"bot\"")
        && f.contains(&pub_id)
        && !f.contains("vpsAlias")
        && !f.contains("visibility")));
    assert!(
        reopen_frames
            .iter()
            .any(|f| f.contains("\"kind\":\"sections\"") && f.contains("PubDept"))
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn paired_thread_writes_enforce_hidden_bot_404_narrowing_notifications_and_sse_isolation() {
    use futures_util::Stream;
    use std::pin::Pin;

    let (app, dir) = place();
    let pub_bot = call(&app, "POST", "/api/bots", r#"{"name":"PublicBot"}"#)
        .await
        .1["bot"]
        .clone();
    let pub_id = pub_bot["id"].as_str().unwrap().to_owned();
    let pub_main = pub_bot["threadId"].as_str().unwrap().to_owned();
    let hidden_bot = call(&app, "POST", "/api/bots", r#"{"name":"HiddenBot"}"#)
        .await
        .1["bot"]
        .clone();
    let hidden_id = hidden_bot["id"].as_str().unwrap().to_owned();
    let hidden_main = hidden_bot["threadId"].as_str().unwrap().to_owned();

    let pub_msg_id: String;
    let hidden_msg_id: String;
    {
        let mut store = app.store();
        let pub_idx = store.bots.iter().position(|b| b["id"] == pub_id).unwrap();
        store.bots[pub_idx].insert("vpsAlias".into(), json!("pub-vps"));
        store.bots[pub_idx].insert("visibility".into(), json!("everyone"));
        let hid_idx = store
            .bots
            .iter()
            .position(|b| b["id"] == hidden_id)
            .unwrap();
        store.bots[hid_idx].insert("visibility".into(), json!("admins"));
        let msg = store
            .append_message(
                &pub_main,
                crate::js::obj(json!({ "role": "user", "kind": "text", "text": "hello pub" })),
            )
            .unwrap();
        pub_msg_id = msg["id"].as_str().unwrap().to_owned();
        let hmsg = store
            .append_message(
                &hidden_main,
                crate::js::obj(json!({ "role": "user", "kind": "text", "text": "secret hidden" })),
            )
            .unwrap();
        hidden_msg_id = hmsg["id"].as_str().unwrap().to_owned();
        store.log_notification(&crate::js::obj(json!({
            "kind": "reply",
            "botId": pub_id,
            "botName": "PublicBot",
            "threadId": pub_main,
            "title": "pub-reply",
            "body": "done",
        })));
        store.log_notification(&crate::js::obj(json!({
            "kind": "spend",
            "botId": pub_id,
            "botName": "PublicBot",
            "threadId": pub_main,
            "title": "pub-spend",
            "body": "cap reached",
        })));
    }

    let member = Viewer::Member { email: None };

    // 1) Hidden bot returns gate 404 "no such bot" across ALL 6 thread write routes for client.
    for (method, path, body) in [
        (
            "POST",
            format!("/api/bots/{hidden_id}/tasks"),
            r#"{"title":"x"}"#,
        ),
        (
            "POST",
            format!("/api/bots/{hidden_id}/tasks/{hidden_main}"),
            "",
        ),
        (
            "PATCH",
            format!("/api/bots/{hidden_id}/tasks/{hidden_main}"),
            r#"{"title":"y"}"#,
        ),
        (
            "DELETE",
            format!("/api/bots/{hidden_id}/tasks/{hidden_main}"),
            "",
        ),
        (
            "POST",
            format!("/api/bots/{hidden_id}/tasks/delete"),
            r#"{"threadIds":["t1"]}"#,
        ),
        (
            "POST",
            format!("/api/bots/{hidden_id}/tasks/{hidden_main}/forks"),
            &format!(r#"{{"messageId":"{hidden_msg_id}"}}"#),
        ),
    ] {
        let (st, res) = call_as(&app, member.clone(), method, &path, body).await;
        assert_eq!(st, 404, "{method} {path}");
        assert_eq!(res["error"], json!("no such bot"), "{method} {path}");
    }

    // 2) Client permission checks on create/patch tasks.
    let (st, res) = call_as(
        &app,
        member.clone(),
        "POST",
        &format!("/api/bots/{pub_id}/tasks"),
        r#"{"cwd":"/tmp"}"#,
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(
        res["error"],
        json!("Choosing a working folder requires the admin scope")
    );
    let (st, res) = call_as(
        &app,
        member.clone(),
        "PATCH",
        &format!("/api/bots/{pub_id}/tasks/{pub_main}"),
        r#"{"updateBotDefault":true}"#,
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(res["errorKey"], json!("serverError.model.defaultAdmin"));

    // 3) Open admin & client SSE streams, then run all 6 thread write routes on pub & hidden.
    let open_stream = |viewer: Viewer, is_admin: bool| {
        let app = Arc::clone(&app);
        async move {
            match app
                .handle(Incoming {
                    method: "GET",
                    path: "/api/events",
                    query: "",
                    last_event_id: None,
                    viewer,
                    is_admin,
                    is_paired_session: true,
                    companion: false,
                    actor_key: None,
                    sender: None,
                    session_id: None,
                    session_live: None,
                    authorization: None,
                    content_type: None,
                    content_length: None,
                    range: None,
                    if_none_match: None,
                    companion_device: None,
                    has_origin: false,
                    is_same_origin: true,
                    is_service: false,
                    companion_device_header: None,
                    computer_secret: None,
                    body: &[],
                    body_too_large: false,
                })
                .await
            {
                Answer::Events(stream) => stream,
                _ => panic!("expected Answer::Events"),
            }
        }
    };
    let drain = |stream: &mut EventStream| -> Vec<String> {
        let mut out = Vec::new();
        let waker = futures_util::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        while let std::task::Poll::Ready(Some(frame)) = Pin::new(&mut *stream).poll_next(&mut cx) {
            if !frame.starts_with(": keepalive") {
                out.push(frame.to_string());
            }
        }
        out
    };
    let mut admin_stream = open_stream(Viewer::All, true).await;
    let mut client_stream = open_stream(member.clone(), false).await;
    let _ = drain(&mut admin_stream);
    let _ = drain(&mut client_stream);

    let assert_narrowed = |bot: &Value| {
        assert!(bot.get("vpsAlias").is_none(), "vpsAlias leaked: {bot}");
        assert!(bot.get("visibility").is_none(), "visibility leaked: {bot}");
    };

    let (st, created) = call_as(
        &app,
        member.clone(),
        "POST",
        &format!("/api/bots/{pub_id}/tasks"),
        r#"{"title":"Client Thread","select":false}"#,
    )
    .await;
    assert_eq!(st, 201);
    assert_narrowed(&created["bot"]);
    let t1 = created["task"]["threadId"].as_str().unwrap().to_owned();

    let (st, patched) = call_as(
        &app,
        member.clone(),
        "PATCH",
        &format!("/api/bots/{pub_id}/tasks/{t1}"),
        r#"{"title":"Client Renamed","pinned":true}"#,
    )
    .await;
    assert_eq!(st, 200);
    assert_narrowed(&patched["bot"]);

    let (st, opened) = call_as(
        &app,
        member.clone(),
        "POST",
        &format!("/api/bots/{pub_id}/tasks/{pub_main}?messages=0"),
        "",
    )
    .await;
    assert_eq!(st, 200);
    assert_narrowed(&opened["bot"]);
    let (_, owner_notices) = call(&app, "GET", "/api/notifications", "").await;
    let notices = owner_notices["notifications"].as_array().unwrap();
    assert_eq!(
        notices.iter().find(|n| n["title"] == "pub-reply").unwrap()["read"],
        json!(true)
    );
    assert_eq!(
        notices.iter().find(|n| n["title"] == "pub-spend").unwrap()["read"],
        json!(false)
    );

    let (st, forked) = call_as(
        &app,
        member.clone(),
        "POST",
        &format!("/api/bots/{pub_id}/tasks/{pub_main}/forks"),
        &format!(r#"{{"messageId":"{pub_msg_id}"}}"#),
    )
    .await;
    assert_eq!(st, 201);
    assert_narrowed(&forked["bot"]);
    let f1 = forked["task"]["threadId"].as_str().unwrap().to_owned();

    let (st, del1) = call_as(
        &app,
        member.clone(),
        "DELETE",
        &format!("/api/bots/{pub_id}/tasks/{t1}"),
        "",
    )
    .await;
    assert_eq!(st, 200);
    assert_narrowed(&del1["bot"]);

    let (st, bulk) = call_as(
        &app,
        member.clone(),
        "POST",
        &format!("/api/bots/{pub_id}/tasks/delete"),
        &format!(r#"{{"threadIds":["{f1}","missing"]}}"#),
    )
    .await;
    assert_eq!(st, 200);
    assert_narrowed(&bulk["bot"]);
    assert_eq!(bulk["deleted"], json!([f1]));

    // Admin thread writes on hidden bot must NEVER leak to client_stream.
    let (st, h_created) = call(
        &app,
        "POST",
        &format!("/api/bots/{hidden_id}/tasks"),
        r#"{"title":"Secret Hidden Thread","select":false}"#,
    )
    .await;
    assert_eq!(st, 201);
    let ht1 = h_created["task"]["threadId"].as_str().unwrap().to_owned();
    let (st, _) = call(
        &app,
        "PATCH",
        &format!("/api/bots/{hidden_id}/tasks/{ht1}"),
        r#"{"title":"Secret Renamed"}"#,
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = call(
        &app,
        "DELETE",
        &format!("/api/bots/{hidden_id}/tasks/{ht1}"),
        "",
    )
    .await;
    assert_eq!(st, 200);

    let admin_joined = drain(&mut admin_stream).join("\n");
    let client_joined = drain(&mut client_stream).join("\n");
    assert!(admin_joined.contains("Secret Hidden Thread"));
    assert!(admin_joined.contains("Secret Renamed"));
    assert!(client_joined.contains("Client Thread"));
    assert!(client_joined.contains("Client Renamed"));
    assert!(!client_joined.contains("Secret Hidden Thread"));
    assert!(!client_joined.contains("Secret Renamed"));
    assert!(!client_joined.contains(&hidden_id));
    assert!(!client_joined.contains("pub-vps"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn thread_starters_records_paired_creates_and_forks_ignores_loopback_and_retains_on_delete() {
    let (app, dir) = place();
    let starters_file = dir.join("thread-starters.json");
    let (st, made) = call(&app, "POST", "/api/bots", r#"{"name":"Starter Bot"}"#).await;
    assert_eq!(st, 201);
    let bot_id = made["bot"]["id"].as_str().unwrap().to_owned();
    let main_thread = made["bot"]["threadId"].as_str().unwrap().to_owned();
    let msg_id = made["bot"]["messages"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Loopback create and fork never write thread-starters.json.
    let (st, lb_task) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/tasks"),
        r#"{"title":"Loopback Task","select":false}"#,
    )
    .await;
    assert_eq!(st, 201);
    let lb_tid = lb_task["task"]["threadId"].as_str().unwrap().to_owned();
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/tasks/{main_thread}/forks"),
        &format!(r#"{{"messageId":"{msg_id}"}}"#),
    )
    .await;
    assert_eq!(st, 201);
    assert!(
        !starters_file.exists(),
        "loopback create/fork must not create thread-starters.json"
    );

    // Paired admin session create and paired client session fork write exact person keys.
    let admin_key = auth_rs::person_key("admin-sess-1", None);
    let client_key = auth_rs::person_key("client-sess-2", None);
    let paired_call = |is_admin: bool, viewer: Viewer, key: String, path: String, body: String| {
        let app = Arc::clone(&app);
        async move {
            match app
                .handle(Incoming {
                    method: "POST",
                    path: &path,
                    query: "",
                    last_event_id: None,
                    viewer,
                    is_admin,
                    is_paired_session: true,
                    companion: false,
                    actor_key: Some(key),
                    sender: None,
                    session_id: None,
                    session_live: None,
                    authorization: None,
                    content_type: None,
                    content_length: None,
                    range: None,
                    if_none_match: None,
                    companion_device: None,
                    has_origin: false,
                    is_same_origin: true,
                    is_service: false,
                    companion_device_header: None,
                    computer_secret: None,
                    body: body.as_bytes(),
                    body_too_large: false,
                })
                .await
            {
                Answer::Json(s, b) => (s, serde_json::from_str::<Value>(&b).unwrap()),
                _ => panic!("expected json"),
            }
        }
    };

    let (st, p_task) = paired_call(
        true,
        Viewer::All,
        admin_key.clone(),
        format!("/api/bots/{bot_id}/tasks"),
        r#"{"title":"Paired Task","select":false}"#.to_owned(),
    )
    .await;
    assert_eq!(st, 201);
    let p_tid = p_task["task"]["threadId"].as_str().unwrap().to_owned();

    let (st, p_fork) = paired_call(
        false,
        Viewer::Member { email: None },
        client_key.clone(),
        format!("/api/bots/{bot_id}/tasks/{main_thread}/forks"),
        format!(r#"{{"messageId":"{msg_id}"}}"#),
    )
    .await;
    assert_eq!(st, 201);
    let p_fid = p_fork["task"]["threadId"].as_str().unwrap().to_owned();

    let raw = std::fs::read_to_string(&starters_file).unwrap();
    assert_eq!(
        raw,
        format!(r#"{{"{p_tid}":"{admin_key}","{p_fid}":"{client_key}"}}"#) + "\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&starters_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Deleting both threads and even the bot retains entries in thread-starters.json.
    let (st, _) = call(
        &app,
        "DELETE",
        &format!("/api/bots/{bot_id}/tasks/{p_tid}"),
        "",
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/tasks/delete"),
        &format!(r#"{{"threadIds":["{p_fid}","{lb_tid}"]}}"#),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = call(&app, "DELETE", &format!("/api/bots/{bot_id}"), "").await;
    assert_eq!(st, 200);
    assert_eq!(std::fs::read_to_string(&starters_file).unwrap(), raw);

    // Reopening the place preserves existing entries and appends new ones.
    drop(app);
    let env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
    let app2 = App::open(Settings::load(&dir, &env).unwrap()).unwrap();
    let (st, made2) = call(&app2, "POST", "/api/bots", r#"{"name":"Starter Bot 2"}"#).await;
    assert_eq!(st, 201);
    let bot2 = made2["bot"]["id"].as_str().unwrap().to_owned();
    let (st, p_task2) = match app2
        .handle(Incoming {
            method: "POST",
            path: &format!("/api/bots/{bot2}/tasks"),
            query: "",
            last_event_id: None,
            viewer: Viewer::All,
            is_admin: true,
            is_paired_session: true,
            companion: false,
            actor_key: Some(admin_key.clone()),
            sender: None,
            session_id: None,
            session_live: None,
            authorization: None,
            content_type: None,
            content_length: None,
            range: None,
            if_none_match: None,
            companion_device: None,
            has_origin: false,
            is_same_origin: true,
            is_service: false,
            companion_device_header: None,
            computer_secret: None,
            body: br#"{"title":"After Reopen","select":false}"#,
            body_too_large: false,
        })
        .await
    {
        Answer::Json(s, b) => (s, serde_json::from_str::<Value>(&b).unwrap()),
        _ => panic!("expected json"),
    };
    assert_eq!(st, 201);
    let p_tid2 = p_task2["task"]["threadId"].as_str().unwrap().to_owned();
    let raw2 = std::fs::read_to_string(&starters_file).unwrap();
    assert_eq!(
        raw2,
        format!(r#"{{"{p_tid}":"{admin_key}","{p_fid}":"{client_key}","{p_tid2}":"{admin_key}"}}"#)
            + "\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn paired_messages_and_interrupt_enforce_pinned_thread_hidden_bot_and_cross_thread() {
    let (app, dir) = place();
    let (st, created) = call(&app, "POST", "/api/bots", r#"{"name":"Msg Unit 9"}"#).await;
    assert_eq!(st, 201);
    let pub_id = created["bot"]["id"].as_str().unwrap().to_owned();
    let pub_thread = created["bot"]["threadId"].as_str().unwrap().to_owned();

    let (st, created_hid) = call(&app, "POST", "/api/bots", r#"{"name":"Hidden Unit 9"}"#).await;
    assert_eq!(st, 201);
    let hid_id = created_hid["bot"]["id"].as_str().unwrap().to_owned();
    let hid_thread = created_hid["bot"]["threadId"].as_str().unwrap().to_owned();
    let (st, _) = call(
        &app,
        "PATCH",
        &format!("/api/bots/{hid_id}"),
        r#"{"visibility":{"people":["alice@example.test"]}}"#,
    )
    .await;
    assert_eq!(st, 200);

    let send_req = |viewer: Viewer,
                    is_admin: bool,
                    is_paired: bool,
                    companion: bool,
                    path: String,
                    body: String| {
        let app = Arc::clone(&app);
        async move {
            app.handle(Incoming {
                method: "POST",
                path: &path,
                query: "",
                last_event_id: None,
                viewer,
                is_admin,
                is_paired_session: is_paired,
                companion,
                actor_key: None,
                sender: is_paired
                    .then(|| json!({ "name": "Alice", "id": auth_rs::person_key("s1", None) })),
                session_id: None,
                session_live: None,
                authorization: None,
                content_type: None,
                content_length: None,
                range: None,
                if_none_match: None,
                companion_device: None,
                has_origin: false,
                is_same_origin: true,
                is_service: false,
                companion_device_header: None,
                computer_secret: None,
                body: body.as_bytes(),
                body_too_large: false,
            })
            .await
        }
    };

    // 1) Hidden bot: anonymous client gets gate 404 before body parsing / unported checks;
    //    email-matched member passes the gate and reaches normal route validation / 200.
    for (path, body) in [
        (format!("/api/bots/{hid_id}/messages"), "{bad json"),
        (
            format!("/api/bots/{hid_id}/messages"),
            r#"{"text":"hi","mode":"goal"}"#,
        ),
        (format!("/api/bots/{hid_id}/interrupt"), "{bad json"),
        (format!("/api/bots/{hid_id}/interrupt"), "{}"),
    ] {
        match send_req(
            Viewer::Member { email: None },
            false,
            true,
            false,
            path,
            body.to_owned(),
        )
        .await
        {
            Answer::Json(404, raw) => assert_eq!(raw, r#"{"error":"no such bot"}"#),
            _ => panic!("expected gate 404 no such bot for anonymous client"),
        }
    }
    match send_req(
        Viewer::Member {
            email: Some("alice@example.test".to_owned()),
        },
        false,
        true,
        false,
        format!("/api/bots/{hid_id}/interrupt"),
        "{}".to_owned(),
    )
    .await
    {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"ok":true}"#),
        _ => panic!("expected 200 ok for email-matched member on 1-thread bot"),
    }

    // 2) Single-thread bot allows omitted threadId on /interrupt (idle -> 200) and /messages
    //    (reaches 501 real-engine guard, NOT 409 pinned-client-thread).
    match send_req(
        Viewer::Member { email: None },
        false,
        true,
        false,
        format!("/api/bots/{pub_id}/interrupt"),
        "".to_owned(),
    )
    .await
    {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"ok":true}"#),
        _ => panic!("expected 200 on single-thread paired interrupt"),
    }
    assert!(matches!(
        send_req(
            Viewer::Member { email: None },
            false,
            true,
            false,
            format!("/api/bots/{pub_id}/messages"),
            r#"{"text":"hello"}"#.to_owned(),
        )
        .await,
        Answer::NotPorted(_)
    ));

    // 3) Add a second thread to pub_id: now omitted threadId returns 409 for paired sessions
    //    and loopback companion requests, while loopback without companion and explicit
    //    threadId pass, and `{"threadId":null}` returns 400 (not 409).
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{pub_id}/tasks"),
        r#"{"title":"Second","select":false}"#,
    )
    .await;
    assert_eq!(st, 201);

    for (viewer, is_admin, is_paired, companion) in [
        (Viewer::All, true, true, false),
        (Viewer::Member { email: None }, false, true, false),
        (Viewer::All, true, false, true),
    ] {
        for (path, body) in [
            (format!("/api/bots/{pub_id}/messages"), r#"{"text":"hi"}"#),
            (format!("/api/bots/{pub_id}/interrupt"), "{}"),
            (format!("/api/bots/{pub_id}/interrupt"), "null"),
            (format!("/api/bots/{pub_id}/interrupt"), ""),
        ] {
            match send_req(
                viewer.clone(),
                is_admin,
                is_paired,
                companion,
                path,
                body.to_owned(),
            )
            .await
            {
                Answer::Json(409, raw) => {
                    let parsed: Value = serde_json::from_str(&raw).unwrap();
                    assert_eq!(parsed["error"], json!(PINNED_CLIENT_THREAD_ERROR));
                }
                _ => panic!("expected 409 pinned-client-thread refusal"),
            }
        }
    }
    // Loopback without companion still omits threadId freely.
    match send_req(
        Viewer::All,
        true,
        false,
        false,
        format!("/api/bots/{pub_id}/interrupt"),
        "{}".to_owned(),
    )
    .await
    {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"ok":true}"#),
        _ => panic!("expected loopback interrupt without companion to succeed"),
    }
    // Explicit `threadId: null` is NOT `undefined`: returns 400, not 409.
    for (path, body) in [
        (
            format!("/api/bots/{pub_id}/messages"),
            r#"{"text":"hi","threadId":null}"#,
        ),
        (
            format!("/api/bots/{pub_id}/interrupt"),
            r#"{"threadId":null}"#,
        ),
    ] {
        match send_req(
            Viewer::Member { email: None },
            false,
            true,
            false,
            path,
            body.to_owned(),
        )
        .await
        {
            Answer::Json(400, raw) => {
                assert_eq!(raw, r#"{"error":"threadId must be a task id"}"#);
            }
            _ => panic!("expected 400 threadId must be a task id for null threadId"),
        }
    }

    // 4) Cross-bot threadId (targeting hidden bot's thread through visible bot) returns 409.
    match send_req(
        Viewer::Member { email: None },
        false,
        true,
        false,
        format!("/api/bots/{pub_id}/messages"),
        format!(r#"{{"text":"hi","threadId":"{hid_thread}"}}"#),
    )
    .await
    {
        Answer::Json(409, raw) => assert_eq!(
            raw,
            r#"{"error":"the bot switched tasks before it could receive the message"}"#
        ),
        _ => panic!("expected 409 on cross-bot message"),
    }
    match send_req(
        Viewer::Member { email: None },
        false,
        true,
        false,
        format!("/api/bots/{pub_id}/interrupt"),
        format!(r#"{{"threadId":"{hid_thread}"}}"#),
    )
    .await
    {
        Answer::Json(409, raw) => assert_eq!(
            raw,
            r#"{"error":"the bot switched tasks before it could be interrupted"}"#
        ),
        _ => panic!("expected 409 on cross-bot interrupt"),
    }

    // 5) Named turnId when idle returns 200 already-stopped.
    match send_req(
        Viewer::Member { email: None },
        false,
        true,
        false,
        format!("/api/bots/{pub_id}/interrupt"),
        format!(r#"{{"threadId":"{pub_thread}","turnId":"stale-turn-1"}}"#),
    )
    .await
    {
        Answer::Json(200, raw) => {
            assert_eq!(raw, r#"{"ok":true,"outcome":"already-stopped"}"#);
        }
        _ => panic!("expected 200 already-stopped"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn internal_hook_route_auth_refusals_ingest_and_late_completion() {
    use crate::internal_cap::{CapabilityKind, MintInput};

    let dir = std::env::temp_dir().join(format!("orb-hook-route-{}", crate::js::new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App::open_with_port(
        crate::config::Settings::load(&dir, &HashMap::new()).unwrap(),
        18899,
        None,
        None,
    )
    .unwrap();
    let (_, created) = call(&app, "POST", "/api/bots", r#"{"name":"Hook Bot"}"#).await;
    let bot_id = created["bot"]["id"].as_str().unwrap().to_owned();
    let thread_id = created["bot"]["threadId"].as_str().unwrap().to_owned();

    let post_hook = |query: &str, auth: Option<String>, body: Vec<u8>| {
        let app = Arc::clone(&app);
        let query = query.to_owned();
        async move {
            match app
                .handle(Incoming {
                    method: "POST",
                    path: "/api/internal/hook",
                    query: &query,
                    last_event_id: None,
                    viewer: Viewer::All,
                    is_admin: true,
                    is_paired_session: false,
                    companion: false,
                    actor_key: None,
                    sender: None,
                    session_id: None,
                    session_live: None,
                    authorization: auth,
                    content_type: None,
                    content_length: None,
                    range: None,
                    if_none_match: None,
                    companion_device: None,
                    has_origin: false,
                    is_same_origin: true,
                    is_service: false,
                    companion_device_header: None,
                    computer_secret: None,
                    body: &body,
                    body_too_large: false,
                })
                .await
            {
                Answer::Json(status, raw) => (status, serde_json::from_str::<Value>(&raw).unwrap()),
                other => panic!(
                    "unexpected answer variant: {}",
                    matches!(other, Answer::Pass)
                ),
            }
        }
    };

    // 1) Unauthenticated / bogus bearer -> 401.
    let (st, v) = post_hook("", None, br#"{}"#.to_vec()).await;
    assert_eq!((st, v), (401, json!({ "error": "unauthorized" })));
    let (st, _) = post_hook("", Some("Bearer bogus".into()), br#"{}"#.to_vec()).await;
    assert_eq!(st, 401);

    // 2) Mint live hooks + agents capabilities under one generation.
    let gen_id = app.internal_caps().begin_generation(&thread_id, None);
    let hooks_tok = app
        .internal_caps()
        .mint(MintInput::hooks(
            &bot_id,
            &thread_id,
            &gen_id,
            Some("full".into()),
        ))
        .unwrap();
    let agents_tok = app
        .internal_caps()
        .mint(MintInput {
            kind: CapabilityKind::Agents,
            ..MintInput::hooks(&bot_id, &thread_id, &gen_id, Some("full".into()))
        })
        .unwrap();
    let hooks_auth = Some(format!("Bearer {hooks_tok}"));
    let agents_auth = Some(format!("Bearer {agents_tok}"));

    // Non-hooks capability -> 403.
    let (st, v) = post_hook("", agents_auth, br#"{}"#.to_vec()).await;
    assert_eq!(
        (st, v),
        (
            403,
            json!({ "error": "this internal capability cannot access that service" })
        )
    );

    // Query param bot/thread mismatch -> 403.
    let (st, v) = post_hook("botId=other", hooks_auth.clone(), br#"{}"#.to_vec()).await;
    assert_eq!(
        (st, v),
        (
            403,
            json!({ "error": "the internal capability belongs to a different bot" })
        )
    );
    let (st, v) = post_hook("fromThreadId=other", hooks_auth.clone(), br#"{}"#.to_vec()).await;
    assert_eq!(
        (st, v),
        (
            403,
            json!({ "error": "the internal capability belongs to a different conversation" })
        )
    );

    // Oversized body (> 1_000_000) -> 413; invalid JSON -> 400.
    let (st, v) = post_hook("", hooks_auth.clone(), vec![b'a'; 1_000_001]).await;
    assert_eq!((st, v), (413, json!({ "error": "body too large" })));
    let (st, v) = post_hook("", hooks_auth.clone(), b"{bad".to_vec()).await;
    assert_eq!((st, v), (400, json!({ "error": "invalid JSON body" })));

    // Forged body botId / threadId -> 403.
    let (st, _) = post_hook(
        "",
        hooks_auth.clone(),
        br#"{"event":"PreCompact","botId":"wrong"}"#.to_vec(),
    )
    .await;
    assert_eq!(st, 403);
    let (st, _) = post_hook(
        "",
        hooks_auth.clone(),
        br#"{"event":"PreCompact","fromThreadId":"wrong"}"#.to_vec(),
    )
    .await;
    assert_eq!(st, 403);

    // 3) Live PreCompact + PostToolUseFailure + SessionStart(compact).
    let (st, v) = post_hook(
        "",
        hooks_auth.clone(),
        br#"{"event":"PreCompact","payload":{"trigger":"manual"}}"#.to_vec(),
    )
    .await;
    assert_eq!((st, v), (200, json!({ "ok": true })));

    let (st, v) = post_hook(
        "",
        hooks_auth.clone(),
        br#"{"event":"PostToolUseFailure","payload":{"tool_name":"Bash","tool_input":{"command":"sleep 999"},"error":"Command timed out after 2m"}}"#.to_vec(),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        v["hookSpecificOutput"]["hookEventName"],
        json!("PostToolUseFailure")
    );

    // 4) Seed a turn with 1 activity row + preview digest, revoke generation via provider completion -> late window opens!
    let turn_id = "turn-late-1";
    {
        let mut store = app.store();
        store
            .append_message(
                &thread_id,
                crate::js::obj(json!({
                    "role": "bot",
                    "kind": "activity",
                    "turnId": turn_id,
                    "tool": { "name": "Bash", "itemId": "tu-late-1", "ok": true }
                })),
            )
            .unwrap();
        let active = store.active_path(&thread_id).unwrap();
        let digest = crate::digest::build_turn_digest(&crate::digest::DigestInput {
            turn_id,
            bot_id: &bot_id,
            thread_id: &thread_id,
            at: 1_000,
            duration_ms: 10,
            activities: &active,
            files: None,
            reply: "Done.",
            error: None,
            usage: None,
            hook_coverage: Some("preview"),
        });
        store
            .append_message(
                &thread_id,
                crate::js::obj(json!({
                    "role": "bot",
                    "kind": "digest",
                    "turnId": turn_id,
                    "text": crate::digest::render_digest(&digest),
                    "digest": Value::Object(digest),
                })),
            )
            .unwrap();
        app.internal_caps().bind_provider_turn(
            &thread_id,
            &gen_id,
            turn_id,
            &active,
            crate::js::now_ms(),
        );
        app.internal_caps().revoke_for_provider_event(
            &thread_id,
            turn_id,
            &active,
            crate::js::now_ms(),
        );
    }

    // Ended-turn bearer ignores non-PostToolUse and refuses forged IDs (403).
    let (st, v) = post_hook(
        "",
        hooks_auth.clone(),
        br#"{"event":"PreCompact","payload":{"trigger":"auto"}}"#.to_vec(),
    )
    .await;
    assert_eq!(
        (st, v),
        (
            200,
            json!({ "ok": true, "ignored": "PreCompact after its turn ended" })
        )
    );
    let (st, _) = post_hook(
        "",
        hooks_auth.clone(),
        br#"{"event":"PostToolUse","botId":"forged","payload":{"tool_use_id":"tu-late-1","tool_response":"x"}}"#.to_vec(),
    )
    .await;
    assert_eq!(st, 403);

    // Late PostToolUse with secret-bearing output saves redacted spill, upgrades digest preview->full, and closes window.
    let (st, v) = post_hook(
        "",
        hooks_auth.clone(),
        br#"{"event":"PostToolUse","payload":{"tool_use_id":"tu-late-1","tool_response":"secret sk-ant-abcdefghijklmnop123456 ok"}}"#.to_vec(),
    )
    .await;
    assert_eq!((st, v), (200, json!({ "ok": true })));

    // After the owed tool is claimed, the ended-turn bearer is rejected with 401.
    let (st, _) = post_hook(
        "",
        hooks_auth.clone(),
        br#"{"event":"PostToolUse","payload":{"tool_use_id":"tu-late-1","tool_response":"again"}}"#
            .to_vec(),
    )
    .await;
    assert_eq!(st, 401);

    // Verify activity fullResult=true, digest hookCoverage="full", receipt stored, and spilled file redacted!
    {
        let mut store = app.store();
        let path = store.active_path(&thread_id).unwrap();
        let act = path
            .iter()
            .find(|m| m.get("tool").and_then(|t| t.get("itemId")) == Some(&json!("tu-late-1")))
            .unwrap();
        assert_eq!(act["tool"]["fullResult"], json!(true));
        let dig = path
            .iter()
            .find(|m| m.get("kind") == Some(&json!("digest")))
            .unwrap();
        assert_eq!(dig["digest"]["hookCoverage"], json!("full"));
        assert!(!dig["text"].as_str().unwrap().contains("from tool previews"));
        assert!(
            store
                .command_receipt("hook.ingest", &format!("{thread_id}:{turn_id}:tu-late-1"))
                .unwrap()
                .is_some()
        );
        let spill_dir = dir.join("tool-results").join(&thread_id);
        let spilled_files: Vec<_> = std::fs::read_dir(&spill_dir).unwrap().collect();
        assert_eq!(spilled_files.len(), 1);
        let spilled = std::fs::read_to_string(spilled_files[0].as_ref().unwrap().path()).unwrap();
        assert!(!spilled.contains("sk-ant-abcdefghijklmnop123456"));
        assert!(spilled.contains("«redacted"));
    }

    // Start a fresh generation and verify SessionStart(compact) replays the completed digest!
    let gen2 = app.internal_caps().begin_generation(&thread_id, None);
    let tok2 = app
        .internal_caps()
        .mint(MintInput::hooks(
            &bot_id,
            &thread_id,
            &gen2,
            Some("full".into()),
        ))
        .unwrap();
    let (st, v) = post_hook(
        "",
        Some(format!("Bearer {tok2}")),
        br#"{"event":"SessionStart","payload":{"source":"compact"}}"#.to_vec(),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        v["context"],
        json!("[What Hook Bot did in an earlier turn: · tools: Bash ×1 · reply: Done.]")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn respond_routes_cover_question_lifecycle_dismissal_late_answer_and_refusals() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("orb-respond-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let fake_cli = dir.join("fake-claude-cli.ts");
    std::fs::write(
        &fake_cli,
        "#!/bin/sh\nread -r _line\nprintf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"Noted.\",\"session_id\":\"s-late\"}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.join("config.json"),
        serde_json::to_string(&json!({
            "instances": {
                "claude": {
                    "driver": "claudeAgent",
                    "config": { "cli": fake_cli.to_string_lossy() }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
    let app = App::open(Settings::load(&dir, &env).unwrap()).unwrap();

    let (st, created) = call(&app, "POST", "/api/bots", r#"{"name":"Ask Bot"}"#).await;
    assert_eq!(st, 201);
    let bot_id = created["bot"]["id"].as_str().unwrap().to_owned();
    let thread_id = created["bot"]["threadId"].as_str().unwrap().to_owned();

    // 400 / 404 basic validation on both /api/bots/:id/respond and /api/threads/:id/respond.
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/respond"),
            r#"{"requestId":"q1","behavior":"bogus"}"#,
        )
        .await,
        (
            400,
            json!({ "error": "behavior must be allow, deny, or answer" })
        )
    );
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/respond"),
            r#"{"requestId":"q1","behavior":"answer","threadId":"bad/id"}"#,
        )
        .await,
        (400, json!({ "error": "threadId must be a task id" }))
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/bots/missing-bot/respond",
            r#"{"requestId":"q1","behavior":"answer"}"#,
        )
        .await,
        (404, json!({ "error": "no such bot" }))
    );
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/respond"),
            r#"{"requestId":"q1","behavior":"answer","threadId":"missing-task"}"#,
        )
        .await,
        (404, json!({ "error": "no such task" }))
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/threads/missing-thread/respond",
            r#"{"requestId":"q1","behavior":"answer"}"#,
        )
        .await,
        (
            404,
            json!({ "error": "nothing is waiting on an answer in this conversation" })
        )
    );

    // 403 refusals: local service non-admin, rememberCommand, non-starter member.
    let Answer::Json(st, body) = app
        .handle(Incoming {
            method: "POST",
            path: &format!("/api/threads/{thread_id}/respond"),
            query: "",
            last_event_id: None,
            viewer: Viewer::All,
            is_admin: false,
            is_paired_session: false,
            companion: false,
            actor_key: None,
            sender: None,
            session_id: None,
            session_live: None,
            authorization: None,
            content_type: None,
            content_length: None,
            range: None,
            if_none_match: None,
            companion_device: None,
            has_origin: false,
            is_same_origin: true,
            is_service: false,
            companion_device_header: None,
            computer_secret: None,
            body: br#"{"requestId":"q1","behavior":"answer","message":"hi"}"#,
            body_too_large: false,
        })
        .await
    else {
        panic!("expected json")
    };
    assert_eq!(st, 403);
    assert!(body.contains("local service can only decline"));

    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/threads/{thread_id}/respond"),
            r#"{"requestId":"q1","behavior":"allow","rememberCommand":true}"#,
        )
        .await
        .0,
        403
    );

    // C4 ported: allow/deny for a non-live permission request answers 200 unavailable (no 501).
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/threads/{thread_id}/respond"),
            r#"{"requestId":"perm-1","behavior":"allow"}"#,
        )
        .await,
        (200, json!({ "ok": true, "outcome": "unavailable" }))
    );

    // Seed proposal, permission, and persistent question cards.
    let (perm_msg_id, q_msg_id) = {
        let mut store = app.store();
        store
            .append_message(
                &thread_id,
                crate::js::obj(json!({
                    "role": "bot",
                    "kind": "card",
                    "card": {
                        "type": "confirm",
                        "title": "Routine",
                        "requestId": "req-prop",
                        "routineRequest": true,
                    }
                })),
            )
            .unwrap();
        let p = store
            .append_message(
                &thread_id,
                crate::js::obj(json!({
                    "role": "bot",
                    "kind": "card",
                    "card": {
                        "type": "confirm",
                        "title": "Bash",
                        "requestId": "req-perm",
                        "requestType": "permission",
                    }
                })),
            )
            .unwrap();
        let q = store
            .append_message(
                &thread_id,
                crate::js::obj(json!({
                    "role": "bot",
                    "kind": "card",
                    "card": {
                        "type": "options",
                        "title": "Which target?",
                        "options": ["staging", "prod"],
                        "requestId": "req-q1",
                        "requestType": "question",
                    }
                })),
            )
            .unwrap();
        (
            p["id"].as_str().unwrap().to_owned(),
            q["id"].as_str().unwrap().to_owned(),
        )
    };

    // Proposal cards (routines) remain 501.
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/threads/{thread_id}/respond"),
            r#"{"requestId":"req-prop","behavior":"allow"}"#,
        )
        .await
        .0,
        501
    );
    // Non-live permission card resolves as 200 unavailable and marks the card dismissed/unavailable.
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/threads/{thread_id}/respond"),
            r#"{"requestId":"req-perm","behavior":"allow"}"#,
        )
        .await,
        (200, json!({ "ok": true, "outcome": "unavailable" }))
    );
    {
        let mut store = app.store();
        let msgs = store.messages_for(&thread_id).unwrap();
        let perm = msgs
            .iter()
            .find(|m| m["id"].as_str() == Some(perm_msg_id.as_str()))
            .unwrap();
        assert_eq!(perm["card"]["answered"], json!("unavailable"));
        assert_eq!(perm["card"]["dismissed"], json!(true));
    }

    // Dismiss before answered -> 409; empty late answer -> 400.
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/respond"),
            r#"{"requestId":"req-q1","behavior":"answer","dismiss":true}"#,
        )
        .await,
        (
            409,
            json!({ "error": "answer this question before dismissing it" })
        )
    );
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/threads/{thread_id}/respond"),
            r#"{"requestId":"req-q1","behavior":"answer","message":"   "}"#,
        )
        .await,
        (400, json!({ "error": "a question answer is required" }))
    );

    // Late answer on idle thread -> 200 { ok: true, outcome: "answered", late: true }.
    let (st, late) = call(
        &app,
        "POST",
        &format!("/api/threads/{thread_id}/respond"),
        r#"{"requestId":"req-q1","behavior":"answer","message":"staging"}"#,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        late,
        json!({ "ok": true, "outcome": "answered", "late": true })
    );

    // Wait for the spawned fake-claude turn to settle so the pool tears down cleanly.
    for _ in 0..80 {
        if !app.store().thread_busy(&bot_id, &thread_id) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(!app.store().thread_busy(&bot_id, &thread_id));

    // Verify exact late-question-<32hex> sendId, replyToId, and patched card.
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    sha2::Digest::update(&mut hasher, format!("{thread_id}:req-q1").as_bytes());
    let expected_send_id = format!(
        "late-question-{}",
        &sha2::Digest::finalize(hasher)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()[..32]
    );
    {
        let mut store = app.store();
        let msgs = store.messages_for(&thread_id).unwrap();
        let user_msg = msgs
            .iter()
            .find(|m| m.get("sendId") == Some(&json!(expected_send_id)))
            .expect("late answer user message");
        assert_eq!(user_msg["replyToId"], json!(q_msg_id));
        assert_eq!(user_msg["text"], json!("staging"));
        let card = msgs
            .iter()
            .find(|m| m.get("id") == Some(&json!(q_msg_id)))
            .unwrap()["card"]
            .as_object()
            .unwrap();
        assert_eq!(card["answered"], json!("answer"));
        assert_eq!(card["answeredText"], json!("staging"));
        assert_eq!(card["dismissed"], json!(false));
        assert_eq!(card["answeredBy"], json!({ "kind": "loopback" }));
    }

    // Idempotent retry with identical text -> 200; conflicting text -> 409.
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/threads/{thread_id}/respond"),
            r#"{"requestId":"req-q1","behavior":"answer","message":"staging"}"#,
        )
        .await,
        (
            200,
            json!({ "ok": true, "outcome": "answered", "late": true })
        )
    );
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/threads/{thread_id}/respond"),
            r#"{"requestId":"req-q1","behavior":"answer","message":"prod"}"#,
        )
        .await,
        (
            409,
            json!({ "error": "this question already has a different recorded answer" })
        )
    );

    // Dismiss answered question card -> 200, then repeat dismiss -> 409.
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/respond"),
            r#"{"requestId":"req-q1","behavior":"answer","dismiss":true}"#,
        )
        .await,
        (200, json!({ "ok": true, "dismissed": true }))
    );
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/respond"),
            r#"{"requestId":"req-q1","behavior":"answer","dismiss":true}"#,
        )
        .await,
        (
            409,
            json!({ "error": "answer this question before dismissing it" })
        )
    );

    // Close pool cleanly before removing temp dir.
    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn internal_routes_follow_original_decision_order_and_never_pass() {
    use crate::internal_cap::{CapabilityKind, MintInput};

    let (app, dir) = place();
    let (bot_id, thread_id) = {
        let store = app.store();
        let bot = &store.bots[0];
        (
            bot["id"].as_str().unwrap().to_owned(),
            bot["threadId"].as_str().unwrap().to_owned(),
        )
    };
    let call_internal = |method: &'static str,
                         path: &'static str,
                         query: &'static str,
                         auth: Option<String>,
                         body: &'static str| {
        let app = Arc::clone(&app);
        async move {
            let ans = app
                .handle(Incoming {
                    method,
                    path,
                    query,
                    last_event_id: None,
                    viewer: Viewer::All,
                    is_admin: true,
                    is_paired_session: false,
                    companion: false,
                    actor_key: None,
                    sender: None,
                    session_id: None,
                    session_live: None,
                    authorization: auth,
                    content_type: None,
                    content_length: None,
                    range: None,
                    if_none_match: None,
                    companion_device: None,
                    has_origin: false,
                    is_same_origin: true,
                    is_service: false,
                    companion_device_header: None,
                    computer_secret: None,
                    body: body.as_bytes(),
                    body_too_large: false,
                })
                .await;
            assert!(
                !matches!(ans, Answer::Pass),
                "{method} {path} must never return Answer::Pass"
            );
            ans
        }
    };

    let gen_id = app.internal_caps().begin_generation(&thread_id, None);
    let hook_token = app
        .internal_caps()
        .mint(MintInput::hooks(
            &bot_id,
            &thread_id,
            &gen_id,
            Some("full".into()),
        ))
        .unwrap();
    let agents_token = app
        .internal_caps()
        .mint(MintInput {
            kind: CapabilityKind::Agents,
            ..MintInput::hooks(&bot_id, &thread_id, &gen_id, Some("full".into()))
        })
        .unwrap();
    let hook_auth = Some(format!("Bearer {hook_token}"));
    let agents_auth = Some(format!("Bearer {agents_token}"));

    // 1. Missing or invalid token -> 401 unauthorized (for any method/path).
    for (method, path, auth) in [
        ("GET", "/api/internal/hook", None),
        ("POST", "/api/internal/hook", None),
        ("GET", "/api/internal/agents", None),
        (
            "GET",
            "/api/internal/hook",
            Some("Bearer not-a-valid-token".to_owned()),
        ),
        ("GET", "/api/internal/unknown", None),
    ] {
        match call_internal(method, path, "", auth, "").await {
            Answer::Json(401, raw) => assert_eq!(raw, r#"{"error":"unauthorized"}"#),
            _ => panic!("expected 401 for {method} {path}"),
        }
    }

    // 2. Valid hooks token + GET /api/internal/hook -> 404 unknown internal endpoint (never 401/Pass).
    match call_internal("GET", "/api/internal/hook", "", hook_auth.clone(), "").await {
        Answer::Json(404, raw) => {
            assert_eq!(raw, r#"{"error":"unknown internal endpoint"}"#)
        }
        _ => panic!("expected 404 for GET /api/internal/hook with valid hook token"),
    }

    // 3. Valid hooks token + wrong service path (/api/internal/agents or /api/internal/unknown) -> 403 kind mismatch.
    for path in [
        "/api/internal/agents",
        "/api/internal/data/mcp",
        "/api/internal/unknown",
    ] {
        match call_internal("GET", path, "", hook_auth.clone(), "").await {
            Answer::Json(403, raw) => assert_eq!(
                raw,
                r#"{"error":"this internal capability cannot access that service"}"#
            ),
            _ => panic!("expected 403 capability kind mismatch for {path}"),
        }
    }

    // 4. Valid hooks token + mismatched query bot/thread -> 403 BEFORE 404/route check.
    match call_internal(
        "GET",
        "/api/internal/hook",
        "self=other",
        hook_auth.clone(),
        "",
    )
    .await
    {
        Answer::Json(403, raw) => assert_eq!(
            raw,
            r#"{"error":"the internal capability belongs to a different bot"}"#
        ),
        _ => panic!("expected 403 bot query mismatch"),
    }
    match call_internal(
        "GET",
        "/api/internal/hook",
        "fromThreadId=other",
        hook_auth.clone(),
        "",
    )
    .await
    {
        Answer::Json(403, raw) => assert_eq!(
            raw,
            r#"{"error":"the internal capability belongs to a different conversation"}"#
        ),
        _ => panic!("expected 403 thread query mismatch"),
    }

    // 5. Valid agents token: known unported route -> 501; unknown route or wrong method -> 404;
    //    path-first wrong method -> 405.
    assert!(matches!(
        call_internal("GET", "/api/internal/agents", "", agents_auth.clone(), "").await,
        Answer::NotPorted(_)
    ));
    assert!(matches!(
        call_internal(
            "POST",
            "/api/internal/threads/t1/close",
            "",
            agents_auth.clone(),
            "{}"
        )
        .await,
        Answer::NotPorted(_)
    ));
    match call_internal(
        "POST",
        "/api/internal/agents",
        "",
        agents_auth.clone(),
        "{}",
    )
    .await
    {
        Answer::Json(404, raw) => assert_eq!(raw, r#"{"error":"unknown internal endpoint"}"#),
        _ => panic!("expected 404 for wrong method on /api/internal/agents"),
    }
    match call_internal("GET", "/api/internal/nope", "", agents_auth.clone(), "").await {
        Answer::Json(404, raw) => assert_eq!(raw, r#"{"error":"unknown internal endpoint"}"#),
        _ => panic!("expected 404 for unknown /api/internal/nope"),
    }
    match call_internal("GET", "/api/internal/bursts", "", agents_auth.clone(), "").await {
        Answer::Json(405, raw) => assert_eq!(raw, r#"{"error":"method not allowed"}"#),
        _ => panic!("expected 405 for GET /api/internal/bursts"),
    }

    // 6. ownMcpHttpRoutes (`/api/internal/mcp-http/*`): 404 unknown, 405 non-POST, 401 no bearer, 202 empty/notification POST+bearer.
    match call_internal("GET", "/api/internal/mcp-http/nope", "", None, "").await {
        Answer::Json(404, raw) => assert_eq!(raw, r#"{"error":"no such MCP server"}"#),
        _ => panic!("expected 404 for unknown mcp-http server"),
    }
    match call_internal("GET", "/api/internal/mcp-http/agents", "", None, "").await {
        Answer::Empty(405, Some(("allow", "POST"))) => {}
        _ => panic!("expected 405 allow: POST for GET /api/internal/mcp-http/agents"),
    }
    match call_internal("POST", "/api/internal/mcp-http/agents", "", None, "{}").await {
        Answer::Json(401, raw) => assert_eq!(raw, r#"{"error":"unauthorized"}"#),
        _ => panic!("expected 401 for POST /api/internal/mcp-http/agents without bearer"),
    }
    assert!(matches!(
        call_internal(
            "POST",
            "/api/internal/mcp-http/agents",
            "",
            agents_auth,
            "{}"
        )
        .await,
        Answer::Empty(202, None)
    ));

    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn route_table_labels_are_unique_and_precedence_is_preserved() {
    let mut seen = std::collections::HashSet::new();
    let mut labels = Vec::new();
    for group in ROUTE_GROUPS {
        for spec in *group {
            assert!(
                seen.insert(spec.label),
                "duplicate route table label: {}",
                spec.label
            );
            assert_eq!(
                route_paired_allowed(spec.label),
                spec.paired_allowed,
                "route_paired_allowed mismatch for {}",
                spec.label
            );
            labels.push(spec.label);
        }
    }
    assert_eq!(labels.first().copied(), Some("/api/internal/*"));
    let delete_pos = labels
        .iter()
        .position(|l| *l == "POST /api/bots/{id}/tasks/delete")
        .unwrap();
    let open_pos = labels
        .iter()
        .position(|l| *l == "POST /api/bots/{id}/tasks/{thread}")
        .unwrap();
    assert!(delete_pos < open_pos);
    assert_eq!(
        match_route("POST", "/api/bots/b1/tasks/delete").map(|s| s.label),
        Some("POST /api/bots/{id}/tasks/delete")
    );
    assert_eq!(
        match_route("POST", "/api/bots/b1/tasks/t1").map(|s| s.label),
        Some("POST /api/bots/{id}/tasks/{thread}")
    );
    assert_eq!(
        match_route("GET", "/api/internal/hook").map(|s| s.label),
        Some("/api/internal/*")
    );
    assert!(!route_paired_allowed("GET /api/unknown"));
}

#[tokio::test]
async fn f16_memory_routes_enforce_501_guards_visibility_permissions_and_cleanup() {
    let dir = std::env::temp_dir().join(format!("orb-f16-mem-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.json"),
        r#"{"profile":{"name":"Alex","aboutMe":"Line A\n- 2026-11-28 · learned by Bot · Prefers Rust"},"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("profile-learned.json"),
        r#"{"learned":[{"id":"fact-1","text":"Prefers Rust","line":"- 2026-11-28 · learned by Bot · Prefers Rust","botId":"b1","botName":"Bot","at":1790000000000}],"removed":[],"forgotten":[]}"#,
    )
    .unwrap();
    let env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
    let app = App::open(Settings::load(&dir, &env).unwrap()).unwrap();

    let (status, made) = call(&app, "POST", "/api/bots", r#"{"name":"MemTest"}"#).await;
    assert_eq!(status, 201);
    let bot_id = made["bot"]["id"].as_str().unwrap().to_owned();

    // 1. Write topic, check 409 conflict, 413 too-large, 400 symlink escape, and journal revert.
    let (s, w1) = call(
        &app,
        "PUT",
        &format!("/api/bots/{bot_id}/memory/file"),
        r#"{"path":"memory/notes.md","text":"First\n"}"#,
    )
    .await;
    assert_eq!(s, 200);
    let h1 = w1["hash"].as_str().unwrap().to_owned();
    let created_id = w1["entry"]["id"].as_str().unwrap().to_owned();

    let (s, conflict) = call(
        &app,
        "PUT",
        &format!("/api/bots/{bot_id}/memory/file"),
        r#"{"path":"memory/notes.md","text":"Second\n","expectedHash":"wrong"}"#,
    )
    .await;
    assert_eq!(s, 409);
    assert_eq!(conflict["code"], json!("conflict"));
    assert_eq!(conflict["currentHash"], json!(h1));

    let huge = "a".repeat(260 * 1024);
    let (s, too_large) = call(
        &app,
        "PUT",
        &format!("/api/bots/{bot_id}/memory/file"),
        &json!({ "path": "memory/notes.md", "text": huge }).to_string(),
    )
    .await;
    assert_eq!(s, 413);
    assert_eq!(too_large["code"], json!("too-large"));
    // Legacy PUT /memory maps too-large to 400.
    let (s, _) = call(
        &app,
        "PUT",
        &format!("/api/bots/{bot_id}/memory"),
        &json!({ "text": huge }).to_string(),
    )
    .await;
    assert_eq!(s, 400);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mem_mode = std::fs::metadata(dir.join("workspaces").join(&bot_id).join("memory"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mem_mode, 0o700);
        let file_mode =
            std::fs::metadata(dir.join("workspaces").join(&bot_id).join("memory/notes.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
        assert_eq!(file_mode, 0o600);
        let outside = dir.join("outside.md");
        std::fs::write(&outside, "secret").unwrap();
        let link = dir
            .join("workspaces")
            .join(&bot_id)
            .join("memory/escape.md");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let (s, esc) = call(
            &app,
            "GET",
            &format!("/api/bots/{bot_id}/memory/file?path=memory/escape.md"),
            "",
        )
        .await;
        assert_eq!(s, 400);
        assert_eq!(esc["code"], json!("path"));
        let _ = std::fs::remove_file(&link);
    }

    // Revert created topic removes it cleanly.
    let (s, rev) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/memory/journal/{created_id}/revert"),
        "{}",
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(rev["exists"], json!(false));

    // 2. memory/open: loopback -> 501; paired session -> 403 with workspacePath.
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/memory/open"),
        r#"{"target":"folder"}"#,
    )
    .await;
    assert_eq!(s, 501);
    let (s, open_paired) = call_as(
        &app,
        Viewer::Member {
            email: Some("member@example.test".to_owned()),
        },
        "POST",
        &format!("/api/bots/{bot_id}/memory/open"),
        r#"{"target":"obsidian"}"#,
    )
    .await;
    assert_eq!(s, 403);
    assert!(
        open_paired["workspacePath"]
            .as_str()
            .unwrap()
            .contains(&bot_id)
    );

    // 3. tidy 501 guard before mutation: organize candidate triggers 501 and writes no memory-upkeep.json.
    let (s, _) = call(
        &app,
        "PUT",
        &format!("/api/bots/{bot_id}/memory"),
        r##"{"text":"# Memory\n\n- 2026-11-28 · Asha works on project Atlas\n"}"##,
    )
    .await;
    assert_eq!(s, 200);
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/memory/tidy"),
        "{}",
    )
    .await;
    assert_eq!(s, 501);
    assert!(!dir.join("memory-upkeep.json").exists());

    // 4. tidy with 5 person-rule notes triggers contradiction check 501 before mutation.
    let five_rules = (1..=5)
        .map(|i| format!("- 2026-11-2{i} · Always keep rule number {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (s, _) = call(
        &app,
        "PUT",
        &format!("/api/bots/{bot_id}/memory"),
        &json!({ "text": format!("# Memory\n\n{five_rules}\n") }).to_string(),
    )
    .await;
    assert_eq!(s, 200);
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/memory/tidy"),
        "{}",
    )
    .await;
    assert_eq!(s, 501);
    assert!(!dir.join("memory-upkeep.json").exists());

    // 5. tidy with only expired + duplicate person-rule entries succeeds locally and writes memory-upkeep.json.
    let (s, _) = call(
        &app,
        "PUT",
        &format!("/api/bots/{bot_id}/memory"),
        r##"{"text":"# Memory\n\n- 2025-01-01 · Old temp · until 2025-02-01\n- 2026-11-20 · Always answer briefly\n- 2026-11-21 · Always answer briefly\n"}"##,
    )
    .await;
    assert_eq!(s, 200);
    let (s, tidied) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/memory/tidy"),
        "{}",
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(tidied["report"]["expired"], json!(1));
    assert_eq!(tidied["report"]["duplicates"], json!(1));
    assert!(dir.join("memory-upkeep.json").exists());

    // 6. Hidden bot returns 404 to a paired member on memory endpoints.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/bots/{bot_id}"),
        r#"{"visibility":"admins"}"#,
    )
    .await;
    assert_eq!(s, 200);
    let (s, hidden_mem) = call_as(
        &app,
        Viewer::Member {
            email: Some("member@example.test".to_owned()),
        },
        "GET",
        &format!("/api/bots/{bot_id}/memory"),
        "",
    )
    .await;
    assert_eq!(s, 404);
    assert_eq!(hidden_mem, json!({ "error": "no such bot" }));

    // 7. profile/learned remove updates aboutMe, writes config.json.bak.*, and removes fact.
    let (s, rem) = call(&app, "POST", "/api/profile/learned/fact-1/remove", "{}").await;
    assert_eq!(s, 200);
    assert_eq!(rem["aboutMe"], json!("Line A"));
    assert_eq!(rem["learned"], json!([]));
    let backups: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("config.json.bak."))
        .collect();
    assert_eq!(backups.len(), 1);

    // 8. DELETE /api/bots/{id} cleans up memory-upkeep.json entry too.
    let (s, _) = call(&app, "DELETE", &format!("/api/bots/{bot_id}"), "").await;
    assert_eq!(s, 200);
    let upkeep_raw = std::fs::read_to_string(dir.join("memory-upkeep.json")).unwrap();
    let upkeep_json: Value = serde_json::from_str(&upkeep_raw).unwrap();
    assert!(upkeep_json["bots"].get(&bot_id).is_none());

    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f16_skills_routes_enforce_501_guards_validation_visibility_and_library_lifecycle() {
    let dir = std::env::temp_dir().join(format!("orb-f16-skills-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.json"),
        r#"{"features":{"skillsLibrary":true},"instances":{"claude":{"driver":"claudeAgent","config":{"cli":"/nowhere/claude"}}}}"#,
    )
    .unwrap();
    let env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
    let app = App::open(Settings::load(&dir, &env).unwrap()).unwrap();

    let (s, made) = call(&app, "POST", "/api/bots", r#"{"name":"SkillBot"}"#).await;
    assert_eq!(s, 201);
    let bot_id = made["bot"]["id"].as_str().unwrap().to_owned();

    // 1. POST /skills with valid source returns 501 (network fetch not ported); invalid returns 400.
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/skills"),
        r#"{"source":""}"#,
    )
    .await;
    assert_eq!(s, 400);
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/skills"),
        r#"{"source":"owner/repo"}"#,
    )
    .await;
    assert_eq!(s, 501);

    // 2. skill-template returns installed.enabled == false even when enabled:true, while enabling on disk.
    let skill_md = "---\nname: triage-helper\ndescription: Triage issues\n---\n\n# Triage\n";
    let (s, tpl) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/skill-template"),
        &json!({ "name": "triage-helper", "description": "Triage issues", "source": "template", "text": skill_md, "enabled": true }).to_string(),
    )
    .await;
    assert_eq!(s, 201);
    assert_eq!(tpl["installed"]["enabled"], json!(false));
    let (s, listed) = call(&app, "GET", &format!("/api/bots/{bot_id}/skills"), "").await;
    assert_eq!(s, 200);
    assert_eq!(listed["skills"][0]["enabled"], json!(true));

    // 3. PATCH validates body before bot lookup.
    let (s, _) = call(
        &app,
        "PATCH",
        "/api/bots/no-such-bot-id/skills/triage-helper",
        r#"{"enabled":"yes"}"#,
    )
    .await;
    assert_eq!(s, 400);
    // GET on missing bot returns "no such skill".
    let (s, missing) = call(
        &app,
        "GET",
        "/api/bots/no-such-bot-id/skills/triage-helper",
        "",
    )
    .await;
    assert_eq!(s, 404);
    assert_eq!(missing, json!({ "error": "no such skill" }));

    // 4. Hidden bot returns 404 to a paired member on skills endpoints.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/bots/{bot_id}"),
        r#"{"visibility":"admins"}"#,
    )
    .await;
    assert_eq!(s, 200);
    let (s, hidden) = call_as(
        &app,
        Viewer::Member {
            email: Some("member@example.test".to_owned()),
        },
        "GET",
        &format!("/api/bots/{bot_id}/skills"),
        "",
    )
    .await;
    assert_eq!(s, 404);
    assert_eq!(hidden, json!({ "error": "no such bot" }));

    // 5. Skills library import -> approve -> assign -> unassign.
    let lib_md =
        "---\nname: shared-guide\ndescription: Shared guide\ntags: [ops]\n---\n\n# Guide\n";
    let (s, imp) = call(
        &app,
        "POST",
        "/api/skills-library",
        &json!({ "text": lib_md }).to_string(),
    )
    .await;
    assert_eq!(s, 201);
    assert_eq!(imp["skill"]["enabled"], json!(false));
    let (s, _) = call(
        &app,
        "PATCH",
        "/api/skills-library/shared-guide",
        r#"{"enabled":true}"#,
    )
    .await;
    assert_eq!(s, 200);
    let (s, _) = call(
        &app,
        "PUT",
        &format!("/api/bots/{bot_id}/skills-library"),
        r#"{"skills":["shared-guide"]}"#,
    )
    .await;
    assert_eq!(s, 200);
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/bots/{bot_id}/skills/shared-guide"),
        "",
    )
    .await;
    assert_eq!(s, 200);

    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f29_attachments_team_files_and_thread_media_security_boundaries() {
    let (app, dir) = place();

    let call_raw = |method: &'static str,
                    path: &'static str,
                    query: &'static str,
                    viewer: Viewer,
                    is_paired: bool,
                    actor_key: Option<String>,
                    session_id: Option<String>,
                    content_type: Option<&'static str>,
                    range: Option<&'static str>,
                    body: &'static [u8]| {
        let app = Arc::clone(&app);
        async move {
            app.handle(Incoming {
                method,
                path,
                query,
                last_event_id: None,
                viewer,
                is_admin: !is_paired,
                is_paired_session: is_paired,
                companion: false,
                actor_key,
                sender: None,
                session_id,
                session_live: None,
                authorization: None,
                content_type: content_type.map(str::to_owned),
                content_length: Some(body.len().to_string()),
                range: range.map(str::to_owned),
                if_none_match: None,
                companion_device: None,
                has_origin: false,
                is_same_origin: true,
                is_service: false,
                companion_device_header: None,
                computer_secret: None,
                body,
                body_too_large: false,
            })
            .await
        }
    };

    // 1. All 6 team-files routes answer 404 `no route:` on personal server.
    for (method, path) in [
        ("GET", "/api/team-files"),
        ("GET", "/api/team-files/file"),
        ("PUT", "/api/team-files/file"),
        ("POST", "/api/team-files/folder"),
        ("POST", "/api/team-files/rename"),
        ("POST", "/api/team-files/delete"),
    ] {
        match call_raw(
            method,
            path,
            "",
            Viewer::All,
            false,
            None,
            None,
            Some("application/json"),
            None,
            b"{}",
        )
        .await
        {
            Answer::Json(404, raw) => {
                assert_eq!(raw, format!(r#"{{"error":"no route: {method} {path}"}}"#));
            }
            _ => panic!("expected 404 no route for {method} {path}"),
        }
    }

    // 2. Upload image, check ownership on DELETE (other uploader -> 404), fetch GET 200.
    let uid = "33333333-3333-4333-8333-333333333333";
    let png_bytes: &[u8] = b"\x89PNG\r\n\x1a\nhello-png";
    let img_path = match call_raw(
        "POST",
        "/api/attachments",
        "uploadId=33333333-3333-4333-8333-333333333333",
        Viewer::All,
        true,
        Some("person:alice".into()),
        Some("sess-alice".into()),
        Some("image/png"),
        None,
        png_bytes,
    )
    .await
    {
        Answer::Json(201, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["mime"], "image/png");
            assert_eq!(v["bytes"], png_bytes.len());
            v["path"].as_str().unwrap().to_owned()
        }
        _ => panic!("expected 201 on POST /api/attachments"),
    };
    assert!(img_path.ends_with(&format!("{uid}.png")));

    let del_path: &'static str = Box::leak(format!("/api/attachments/{uid}.png").into_boxed_str());
    match call_raw(
        "DELETE",
        del_path,
        "",
        Viewer::All,
        true,
        Some("person:bob".into()),
        Some("sess-bob".into()),
        None,
        None,
        b"",
    )
    .await
    {
        Answer::Json(404, _) => {}
        _ => panic!("expected 404 when non-owner deletes attachment"),
    }

    match call_raw(
        "GET",
        del_path,
        "",
        Viewer::All,
        false,
        None,
        None,
        None,
        None,
        b"",
    )
    .await
    {
        Answer::Bytes {
            status: 200,
            headers,
            body,
        } => {
            assert_eq!(body, png_bytes);
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "content-type" && v == "image/png")
            );
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "x-content-type-options" && v == "nosniff")
            );
        }
        _ => panic!("expected 200 bytes on GET /api/attachments/{uid}.png"),
    }

    // Create bot & thread; attach image in message -> owner DELETE gets 409 alreadyInMessage.
    let (s, created) = call(&app, "POST", "/api/bots", r#"{"name":"FileBot"}"#).await;
    assert_eq!(s, 201);
    let bot_id = created["bot"]["id"].as_str().unwrap().to_owned();
    let thread_id = created["bot"]["threadId"].as_str().unwrap().to_owned();

    let (bot_msg_id, img_msg_id, tool_msg_id) = {
        let mut store = app.store();
        let bot = store
            .bots
            .iter_mut()
            .find(|b| get_str(b, "id") == Some(&bot_id))
            .unwrap();
        bot.insert(
            "visibility".to_owned(),
            json!({ "people": ["alice@example.test"] }),
        );
        let mut user_msg = Obj::new();
        user_msg.insert("role".into(), json!("user"));
        user_msg.insert("kind".into(), json!("text"));
        user_msg.insert(
            "text".into(),
            json!(format!(
                r#"<attached-image path="{img_path}" name="shot.png" />"#
            )),
        );
        let u_saved = store.append_message(&thread_id, user_msg).unwrap();
        let u_id = get_str(&u_saved, "id").unwrap().to_owned();

        let ws = crate::workspace::workspace_dir(app.data_dir(), &bot_id);
        std::fs::create_dir_all(ws.join(".openmausbot-secrets")).unwrap();
        std::fs::write(ws.join("report.txt"), b"quarterly numbers").unwrap();
        std::fs::write(ws.join(".openmausbot-secrets/key.txt"), b"top-secret").unwrap();

        let mut bot_msg = Obj::new();
        bot_msg.insert("role".into(), json!("bot"));
        bot_msg.insert("kind".into(), json!("text"));
        bot_msg.insert("parentId".into(), json!(u_id));
        bot_msg.insert(
            "text".into(),
            json!("See [report](report.txt) and [secret](.openmausbot-secrets/key.txt)"),
        );
        let b_saved = store.append_message(&thread_id, bot_msg).unwrap();
        let b_id = get_str(&b_saved, "id").unwrap().to_owned();

        let mut img_msg = Obj::new();
        img_msg.insert("role".into(), json!("bot"));
        img_msg.insert("kind".into(), json!("screen"));
        img_msg.insert("png".into(), json!("aGVsbG8="));
        img_msg.insert("mime".into(), json!("image/png"));
        let i_saved = store.append_message(&thread_id, img_msg).unwrap();
        let i_id = get_str(&i_saved, "id").unwrap().to_owned();

        let mut tool_msg = Obj::new();
        tool_msg.insert("role".into(), json!("bot"));
        tool_msg.insert("kind".into(), json!("activity"));
        tool_msg.insert("tool".into(), json!({ "name": "bash", "output": "ok-42" }));
        let t_saved = store.append_message(&thread_id, tool_msg).unwrap();
        let t_id = get_str(&t_saved, "id").unwrap().to_owned();
        (b_id, i_id, t_id)
    };

    match call_raw(
        "DELETE",
        del_path,
        "",
        Viewer::All,
        true,
        Some("person:alice".into()),
        Some("sess-alice".into()),
        None,
        None,
        b"",
    )
    .await
    {
        Answer::Json(409, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["errorKey"], "serverError.attachment.alreadyInMessage");
        }
        _ => panic!("expected 409 when deleting attachment referenced in a message"),
    }

    // 3. Cross-viewer visibility isolation: bob gets 404 on export, image, tool, and message file.
    let bob = Viewer::Member {
        email: Some("bob@example.test".into()),
    };
    let alice = Viewer::Member {
        email: Some("alice@example.test".into()),
    };
    let export_path: &'static str =
        Box::leak(format!("/api/threads/{thread_id}/export").into_boxed_str());
    let img_ep: &'static str =
        Box::leak(format!("/api/threads/{thread_id}/messages/{img_msg_id}/image").into_boxed_str());
    let tool_ep: &'static str =
        Box::leak(format!("/api/threads/{thread_id}/messages/{tool_msg_id}/tool").into_boxed_str());
    let file_ep: &'static str =
        Box::leak(format!("/api/threads/{thread_id}/messages/{bot_msg_id}/file").into_boxed_str());

    for (method, ep) in [
        ("GET", export_path),
        ("GET", img_ep),
        ("GET", tool_ep),
        ("POST", file_ep),
    ] {
        match call_raw(
            method,
            ep,
            "",
            bob.clone(),
            true,
            Some("person:bob".into()),
            Some("sess-bob".into()),
            Some("application/json"),
            None,
            br#"{"path":"report.txt"}"#,
        )
        .await
        {
            Answer::Json(404, raw) => assert_eq!(raw, r#"{"error":"no such conversation"}"#),
            _ => panic!("expected 404 visibility block for bob on {method} {ep}"),
        }
    }

    // 4. Alice succeeds on export, image, tool, and workspace file; secret folder is 403; non-JSON POST is 415.
    match call_raw(
        "GET",
        export_path,
        "format=json",
        alice.clone(),
        true,
        None,
        None,
        None,
        None,
        b"",
    )
    .await
    {
        Answer::Bytes {
            status: 200, body, ..
        } => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["threadId"], thread_id);
        }
        _ => panic!("expected 200 export json for alice"),
    }
    match call_raw(
        "GET",
        img_ep,
        "",
        alice.clone(),
        true,
        None,
        None,
        None,
        None,
        b"",
    )
    .await
    {
        Answer::Bytes {
            status: 200, body, ..
        } => assert_eq!(body, b"hello"),
        _ => panic!("expected 200 image for alice"),
    }
    match call_raw(
        "GET",
        tool_ep,
        "",
        alice.clone(),
        true,
        None,
        None,
        None,
        None,
        b"",
    )
    .await
    {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"output":"ok-42"}"#),
        _ => panic!("expected 200 tool output for alice"),
    }
    match call_raw(
        "POST",
        file_ep,
        "",
        alice.clone(),
        true,
        None,
        None,
        Some("text/plain"),
        None,
        br#"{"path":"report.txt"}"#,
    )
    .await
    {
        Answer::Json(415, _) => {}
        _ => panic!("expected 415 on non-JSON POST message file"),
    }
    match call_raw(
        "POST",
        file_ep,
        "",
        alice.clone(),
        true,
        None,
        None,
        Some("application/json"),
        None,
        br#"{"path":"report.txt"}"#,
    )
    .await
    {
        Answer::Bytes {
            status: 200, body, ..
        } => assert_eq!(body, b"quarterly numbers"),
        _ => panic!("expected 200 workspace file for alice"),
    }
    match call_raw(
        "POST",
        file_ep,
        "",
        alice.clone(),
        true,
        None,
        None,
        Some("application/json"),
        None,
        br#"{"path":".openmausbot-secrets/key.txt"}"#,
    )
    .await
    {
        Answer::Json(403, raw) => assert!(raw.contains("secret")),
        _ => panic!("expected 403 secret folder refusal"),
    }
    match call_raw(
        "POST",
        file_ep,
        "",
        alice,
        true,
        None,
        None,
        Some("application/json"),
        None,
        br#"{"path":"other.txt"}"#,
    )
    .await
    {
        Answer::Json(403, _) => {}
        _ => panic!("expected 403 for unlinked file"),
    }

    // 5. XMind upload explicitly returns 501 NotPorted.
    assert!(matches!(
        call_raw(
            "POST",
            "/api/files",
            "name=map.xmind",
            Viewer::All,
            false,
            None,
            None,
            Some("application/vnd.xmind.workbook"),
            None,
            b"PK\x03\x04",
        )
        .await,
        Answer::NotPorted(_)
    ));

    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f29_security_and_parity_fixes_cover_visibility_limits_range_ref_export_and_404() {
    let (app, dir) = place();

    let send = |method: &'static str,
                path: &'static str,
                query: &'static str,
                viewer: Viewer,
                is_paired: bool,
                content_type: Option<&'static str>,
                range: Option<&'static str>,
                body: &'static [u8],
                body_too_large: bool| {
        let app = Arc::clone(&app);
        async move {
            let is_admin = !matches!(viewer, Viewer::Member { .. });
            app.handle(Incoming {
                method,
                path,
                query,
                last_event_id: None,
                viewer,
                is_admin,
                is_paired_session: is_paired,
                companion: false,
                actor_key: None,
                sender: None,
                session_id: if is_paired {
                    Some("sess-member".to_owned())
                } else {
                    None
                },
                session_live: None,
                authorization: None,
                content_type: content_type.map(str::to_owned),
                content_length: None,
                range: range.map(str::to_owned),
                if_none_match: None,
                companion_device: None,
                has_origin: false,
                is_same_origin: true,
                is_service: false,
                companion_device_header: None,
                computer_secret: None,
                body,
                body_too_large,
            })
            .await
        }
    };

    // (1)A: Attachment visibility — hidden bot avatarUrl, hidden bot thread-only attachment,
    // shared attachment (hidden + visible), and unreferenced upload.
    let uid_avatar = "00000000-0000-4000-8000-800000000001";
    let uid_thread = "00000000-0000-4000-8000-800000000002";
    let uid_shared = "00000000-0000-4000-8000-800000000003";
    let uid_unowned = "00000000-0000-4000-8000-800000000004";
    for uid in [uid_avatar, uid_thread, uid_shared, uid_unowned] {
        app.attachments()
            .save_image_upload(b"\x89PNG\r\n\x1a\nDATA", "image/png", Some(uid))
            .expect("seed attachment");
    }

    let (_, hidden_created) = call(&app, "POST", "/api/bots", r#"{"name":"VaultBot"}"#).await;
    let hidden_bot_id = hidden_created["bot"]["id"].as_str().unwrap().to_owned();
    let hidden_thread_id = hidden_created["bot"]["threadId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, open_created) = call(&app, "POST", "/api/bots", r#"{"name":"OpenBot"}"#).await;
    let open_bot_id = open_created["bot"]["id"].as_str().unwrap().to_owned();
    let open_thread_id = open_created["bot"]["threadId"].as_str().unwrap().to_owned();

    let (bot_msg_id, media_file_path) = {
        let mut store = app.store();
        let hidden = store
            .bots
            .iter_mut()
            .find(|b| get_str(b, "id") == Some(&hidden_bot_id))
            .unwrap();
        hidden.insert("visibility".into(), json!("admins"));
        hidden.insert(
            "avatarUrl".into(),
            json!(format!("/api/attachments/{uid_avatar}.png")),
        );

        let att_dir = app.attachments().attachments_dir().to_path_buf();
        let mut hidden_msg = Obj::new();
        hidden_msg.insert("role".into(), json!("user"));
        hidden_msg.insert("kind".into(), json!("text"));
        hidden_msg.insert(
            "text".into(),
            json!(format!(
                r#"<attached-image path="{}/{uid_thread}.png" name="secret.png" /><attached-image path="{}/{uid_shared}.png" name="shared.png" />"#,
                att_dir.display(),
                att_dir.display()
            )),
        );
        store.append_message(&hidden_thread_id, hidden_msg).unwrap();

        let mut open_msg = Obj::new();
        open_msg.insert("role".into(), json!("user"));
        open_msg.insert("kind".into(), json!("text"));
        open_msg.insert(
            "text".into(),
            json!(format!(
                r#"<attached-image path="{}/{uid_shared}.png" name="shared.png" />"#,
                att_dir.display()
            )),
        );
        // Simulate an in-memory `js::undefined()` slot to verify (1)E strips it on export?format=json.
        open_msg.insert("stoppedBy".into(), crate::js::undefined());
        let saved_open_user = store.append_message(&open_thread_id, open_msg).unwrap();
        let u_id = get_str(&saved_open_user, "id").unwrap().to_owned();

        let ws = crate::workspace::workspace_dir(app.data_dir(), &open_bot_id);
        std::fs::create_dir_all(&ws).unwrap();
        let wav_path = ws.join("clip.wav");
        std::fs::write(&wav_path, b"FAKE-WAV-0123456789").unwrap();
        std::fs::write(ws.join("pic.png"), b"\x89PNG\r\n\x1a\nPIC").unwrap();

        let mut bot_msg = Obj::new();
        bot_msg.insert("role".into(), json!("bot"));
        bot_msg.insert("kind".into(), json!("text"));
        bot_msg.insert("parentId".into(), json!(u_id));
        bot_msg.insert("text".into(), json!("[clip](clip.wav)\n![pic](pic.png)"));
        bot_msg.insert("turnId".into(), crate::js::undefined());
        let saved_bot = store.append_message(&open_thread_id, bot_msg).unwrap();
        (get_str(&saved_bot, "id").unwrap().to_owned(), wav_path)
    };
    assert!(media_file_path.exists());

    let member = Viewer::Member {
        email: Some("bob@example.test".to_owned()),
    };
    let avatar_path: &'static str =
        Box::leak(format!("/api/attachments/{uid_avatar}.png").into_boxed_str());
    let thread_att_path: &'static str =
        Box::leak(format!("/api/attachments/{uid_thread}.png").into_boxed_str());
    let shared_att_path: &'static str =
        Box::leak(format!("/api/attachments/{uid_shared}.png").into_boxed_str());
    let unowned_att_path: &'static str =
        Box::leak(format!("/api/attachments/{uid_unowned}.png").into_boxed_str());

    // Hidden-bot avatarUrl: member gets 404, owner/admin gets 200.
    match send(
        "GET",
        avatar_path,
        "",
        member.clone(),
        true,
        None,
        None,
        b"",
        false,
    )
    .await
    {
        Answer::Json(404, raw) => assert!(raw.contains("no such attachment"), "{raw}"),
        _ => panic!("hidden bot avatarUrl must return 404 for member"),
    }
    assert!(matches!(
        send(
            "GET",
            avatar_path,
            "",
            Viewer::All,
            false,
            None,
            None,
            b"",
            false
        )
        .await,
        Answer::Bytes { status: 200, .. }
    ));

    // Hidden-bot thread-only attachment: member gets 404, owner/admin gets 200.
    match send(
        "GET",
        thread_att_path,
        "",
        member.clone(),
        true,
        None,
        None,
        b"",
        false,
    )
    .await
    {
        Answer::Json(404, raw) => assert!(raw.contains("no such attachment"), "{raw}"),
        _ => panic!("hidden bot thread-only attachment must return 404 for member"),
    }
    assert!(matches!(
        send(
            "GET",
            thread_att_path,
            "",
            Viewer::All,
            false,
            None,
            None,
            b"",
            false
        )
        .await,
        Answer::Bytes { status: 200, .. }
    ));

    // Referenced by BOTH hidden and visible threads -> visible to member (200).
    assert!(matches!(
        send(
            "GET",
            shared_att_path,
            "",
            member.clone(),
            true,
            None,
            None,
            b"",
            false
        )
        .await,
        Answer::Bytes { status: 200, .. }
    ));

    // Unreferenced attachment -> visible to member (200).
    assert!(matches!(
        send(
            "GET",
            unowned_att_path,
            "",
            member.clone(),
            true,
            None,
            None,
            b"",
            false
        )
        .await,
        Answer::Bytes { status: 200, .. }
    ));

    // (1)B: 1,000,000-byte JSON body cap returns 413 "body too large" (both direct slice > limit
    // and front-door body_too_large flag).
    let file_ep: &'static str = Box::leak(
        format!("/api/threads/{open_thread_id}/messages/{bot_msg_id}/file").into_boxed_str(),
    );
    let oversized: &'static [u8] = Box::leak(
        format!(r#"{{"path":"{}"}}"#, "a".repeat(1_000_010))
            .into_bytes()
            .into_boxed_slice(),
    );
    match send(
        "POST",
        file_ep,
        "",
        Viewer::All,
        false,
        Some("application/json"),
        None,
        oversized,
        false,
    )
    .await
    {
        Answer::Json(413, raw) => assert!(raw.contains("body too large"), "{raw}"),
        _ => panic!("expected 413 body too large on >1MB JSON body"),
    }
    match send(
        "POST",
        file_ep,
        "",
        Viewer::All,
        false,
        Some("application/json"),
        None,
        b"",
        true,
    )
    .await
    {
        Answer::Json(413, raw) => assert!(raw.contains("body too large"), "{raw}"),
        _ => panic!("expected 413 body too large when body_too_large flag is set"),
    }
    // POST /api/attachments checks content-type BEFORE body_too_large 413.
    match send(
        "POST",
        "/api/attachments",
        "",
        Viewer::All,
        false,
        Some("text/plain"),
        None,
        b"",
        true,
    )
    .await
    {
        Answer::Json(400, raw) => assert!(raw.contains("content-type must be an image type")),
        _ => panic!("expected 400 content-type check before body_too_large"),
    }
    match send(
        "POST",
        "/api/attachments",
        "",
        Viewer::All,
        false,
        Some("image/png"),
        None,
        b"",
        true,
    )
    .await
    {
        Answer::Json(413, raw) => assert!(raw.contains("image exceeds 10485760 bytes"), "{raw}"),
        _ => panic!("expected 413 image exceeds limit when body_too_large is set"),
    }

    // (1)C: Media link negative suffix Range > u64::MAX returns 206 (not 416).
    let media_url = match send(
        "POST",
        file_ep,
        "",
        Viewer::All,
        false,
        Some("application/json"),
        None,
        br#"{"path":"clip.wav","media":true}"#,
        false,
    )
    .await
    {
        Answer::Bytes {
            status: 200, body, ..
        } => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            v["url"].as_str().unwrap().to_owned()
        }
        _ => panic!("expected 200 media link"),
    };
    let media_query: &'static str = Box::leak(
        media_url
            .split_once('?')
            .unwrap()
            .1
            .to_owned()
            .into_boxed_str(),
    );
    match send(
        "GET",
        file_ep,
        media_query,
        Viewer::All,
        false,
        None,
        Some("bytes=-99999999999999999999"),
        b"",
        false,
    )
    .await
    {
        Answer::Bytes {
            status: 206,
            headers,
            body,
        } => {
            assert_eq!(body, b"FAKE-WAV-0123456789");
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "content-range" && v == "bytes 0-18/19")
            );
        }
        _ => panic!("expected 206 for bytes=-99999999999999999999 on media link"),
    }

    // (1)D: `?preview=1&ref=999999999999999999999` returns 400 "path is required".
    match send(
        "GET",
        file_ep,
        "preview=1&ref=999999999999999999999",
        Viewer::All,
        false,
        None,
        None,
        b"",
        false,
    )
    .await
    {
        Answer::Json(400, raw) => assert!(raw.contains("path is required"), "{raw}"),
        _ => panic!("expected 400 path is required on overflowing numeric ref"),
    }

    // (1)E: `export?format=json` omits `{"$undefined": true}` slots.
    let export_ep: &'static str =
        Box::leak(format!("/api/threads/{open_thread_id}/export").into_boxed_str());
    match send(
        "GET",
        export_ep,
        "format=json",
        Viewer::All,
        false,
        None,
        None,
        b"",
        false,
    )
    .await
    {
        Answer::Bytes {
            status: 200, body, ..
        } => {
            let text = String::from_utf8(body).unwrap();
            assert!(!text.contains("$undefined"), "leaked $undefined: {text}");
            let parsed: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed["messages"].as_array().unwrap().len(), 3);
        }
        _ => panic!("expected 200 on export?format=json"),
    }

    // (1)F: Invalid `/api/attachments/*` paths and `HEAD .../file` return 404 directly (never Pass).
    for (method, bad_path) in [
        ("GET", "/api/attachments/..%2Fconfig.json"),
        ("GET", "/api/attachments/%2e%2e%2f%2e%2e%2fconfig.json"),
        ("GET", "/api/attachments/abc.png%00"),
        ("GET", "/api/attachments/abc.png/"),
        ("HEAD", file_ep),
    ] {
        match send(
            method,
            bad_path,
            "",
            Viewer::All,
            true,
            None,
            None,
            b"",
            false,
        )
        .await
        {
            Answer::Json(404, raw) => {
                assert!(
                    raw.contains(&format!("no route: {method} {bad_path}")),
                    "{raw}"
                );
            }
            _ => panic!("expected direct 404 no route for {method} {bad_path}"),
        }
    }

    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f04_themes_routes_full_lifecycle_assets_etag_head_history_client_refusal() {
    let (app, dir) = place();

    let call = |method: &'static str,
                path: &'static str,
                is_admin: bool,
                is_paired: bool,
                if_none_match: Option<String>,
                body: &'static [u8]| {
        let app = Arc::clone(&app);
        async move {
            app.handle(Incoming {
                method,
                path,
                query: "",
                last_event_id: None,
                viewer: if is_admin {
                    Viewer::All
                } else {
                    Viewer::Member {
                        email: Some("bob@example.test".to_owned()),
                    }
                },
                is_admin,
                is_paired_session: is_paired,
                companion: false,
                actor_key: None,
                sender: None,
                session_id: None,
                session_live: None,
                authorization: None,
                content_type: Some("application/json".to_owned()),
                content_length: None,
                range: None,
                if_none_match,
                companion_device: None,
                has_origin: false,
                is_same_origin: true,
                is_service: false,
                companion_device_header: None,
                computer_secret: None,
                body,
                body_too_large: false,
            })
            .await
        }
    };

    // Non-admin client gets 403 on themes & theme assets.
    match call("GET", "/api/themes", false, true, None, b"").await {
        Answer::Json(403, raw) => assert!(raw.contains("Themes belong to a signed-in person.")),
        _ => panic!("expected 403 for non-admin client on GET /api/themes"),
    }
    match call(
        "GET",
        "/api/theme-assets/ocean/bg.png",
        false,
        true,
        None,
        b"",
    )
    .await
    {
        Answer::Json(403, raw) => assert!(raw.contains("Themes belong to a signed-in person.")),
        _ => panic!("expected 403 for non-admin client on theme asset"),
    }

    // Create theme via PUT /api/themes/ocean.
    match call(
        "PUT",
        "/api/themes/ocean",
        true,
        false,
        None,
        br##"{"theme":{"name":"Ocean","canvas":"#0b192c","accent":"#38bdf8","css":"body{background:url(\"/api/theme-assets/ocean/bg.png\")}"}}"##,
    )
    .await
    {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"ok":true}"#),
        _ => panic!("expected 200 on PUT /api/themes/ocean"),
    }

    // Add a valid PNG asset via ThemeStore, then test GET, HEAD, and ETag 304.
    let png_bytes: Vec<u8> = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];
    app.themes()
        .add_asset("owner", "ocean", "bg.png", &png_bytes)
        .unwrap()
        .unwrap();

    let etag = match call(
        "GET",
        "/api/theme-assets/ocean/bg.png",
        true,
        false,
        None,
        b"",
    )
    .await
    {
        Answer::Bytes {
            status: 200,
            headers,
            body,
        } => {
            assert_eq!(body, png_bytes);
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "Content-Type" && v == "image/png")
            );
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "X-Content-Type-Options" && v == "nosniff")
            );
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "Cross-Origin-Resource-Policy" && v == "same-origin")
            );
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "Content-Security-Policy" && v.contains("sandbox"))
            );
            headers
                .iter()
                .find(|(k, _)| k == "ETag")
                .map(|(_, v)| v.clone())
                .unwrap()
        }
        _ => panic!("expected 200 bytes on GET theme asset"),
    };

    // HEAD returns 200 with Content-Length == png_bytes.len() and empty body.
    match call(
        "HEAD",
        "/api/theme-assets/ocean/bg.png",
        true,
        false,
        None,
        b"",
    )
    .await
    {
        Answer::Bytes {
            status: 200,
            headers,
            body,
        } => {
            assert!(body.is_empty());
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| { k == "Content-Length" && v == &png_bytes.len().to_string() })
            );
        }
        _ => panic!("expected 200 empty body on HEAD theme asset"),
    }

    // If-None-Match matching ETag returns 304 with empty body and no Content-Length.
    match call(
        "GET",
        "/api/theme-assets/ocean/bg.png",
        true,
        false,
        Some(etag),
        b"",
    )
    .await
    {
        Answer::Bytes {
            status: 304,
            headers,
            body,
        } => {
            assert!(body.is_empty());
            assert!(!headers.iter().any(|(k, _)| k == "Content-Length"));
        }
        _ => panic!("expected 304 on matching ETag"),
    }

    // Wear theme + check active + check history + restore.
    match call(
        "PUT",
        "/api/themes/active",
        true,
        false,
        None,
        br#"{"id":"ocean","skin":"midnight"}"#,
    )
    .await
    {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"ok":true}"#),
        _ => panic!("expected 200 on PUT /api/themes/active"),
    }
    match call("GET", "/api/themes/active", true, false, None, b"").await {
        Answer::Json(200, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["id"], "ocean");
            assert_eq!(v["theme"]["name"], "Ocean");
        }
        _ => panic!("expected 200 on GET /api/themes/active"),
    }
    match call("GET", "/api/themes/history", true, false, None, b"").await {
        Answer::Json(200, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert!(v["items"].as_array().unwrap().len() >= 2);
        }
        _ => panic!("expected 200 on GET /api/themes/history"),
    }
    // Restoring index 1 (current look) returns 409 "That is how it looks now."
    match call(
        "POST",
        "/api/themes/history",
        true,
        false,
        None,
        br#"{"index":1}"#,
    )
    .await
    {
        Answer::Json(409, raw) => assert!(raw.contains("That is how it looks now.")),
        _ => panic!("expected 409 restoring current look"),
    }
    // Restoring index 2 succeeds.
    match call(
        "POST",
        "/api/themes/history",
        true,
        false,
        None,
        br#"{"index":2}"#,
    )
    .await
    {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"ok":true}"#),
        _ => panic!("expected 200 restoring previous look"),
    }

    // Duplicate rehomes CSS and copies assets.
    match call(
        "POST",
        "/api/themes/ocean/duplicate",
        true,
        false,
        None,
        br#"{"name":"Ocean Copy"}"#,
    )
    .await
    {
        Answer::Json(200, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["id"], "ocean-copy");
        }
        _ => panic!("expected 200 on duplicate"),
    }
    match call("GET", "/api/themes/ocean-copy", true, false, None, b"").await {
        Answer::Json(200, raw) => {
            assert!(raw.contains("/api/theme-assets/ocean-copy/bg.png"), "{raw}");
        }
        _ => panic!("expected 200 on GET /api/themes/ocean-copy"),
    }

    // Export + import round-trip.
    let exported: &'static [u8] =
        match call("GET", "/api/themes/ocean/export", true, false, None, b"").await {
            Answer::Json(200, raw) => Box::leak(raw.into_bytes().into_boxed_slice()),
            _ => panic!("expected 200 on export"),
        };
    match call("POST", "/api/themes/import", true, false, None, exported).await {
        Answer::Json(200, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["id"], "ocean-2");
        }
        _ => panic!("expected 200 on import"),
    }

    // PATCH rename + wrong method 405 + unknown route 404 + DELETE.
    match call(
        "PATCH",
        "/api/themes/ocean",
        true,
        false,
        None,
        br#"{"name":"Deep Ocean"}"#,
    )
    .await
    {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"ok":true}"#),
        _ => panic!("expected 200 on PATCH"),
    }
    match call("POST", "/api/themes/active", true, false, None, b"{}").await {
        Answer::Json(405, raw) => assert!(raw.contains("GET or PUT")),
        _ => panic!("expected 405 on POST /api/themes/active"),
    }
    match call("GET", "/api/themes/ocean/unknown", true, false, None, b"").await {
        Answer::Json(404, raw) => assert!(raw.contains("No such theme route.")),
        _ => panic!("expected 404 on unknown theme subpath"),
    }
    match call("DELETE", "/api/themes/ocean", true, false, None, b"").await {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"ok":true}"#),
        _ => panic!("expected 200 on DELETE"),
    }

    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f04_sidebar_sections_routes_lifecycle_conflicts_reshow_and_chief_grants() {
    let (app, dir) = place();
    let (default_id, second_id) = {
        let mut store = app.store();
        let default_id = store.bots[0]["id"].as_str().unwrap().to_owned();
        let second = store
            .create_bot(&crate::js::obj(json!({ "name": "Second" })), false, None)
            .unwrap();
        let second_id = second["id"].as_str().unwrap().to_owned();
        // Hide default bot in sidebar to verify `reshowWhenMoved` when moving sections.
        store
            .patch_bot(
                &default_id,
                &crate::js::obj(json!({ "sidebarHidden": true })),
            )
            .unwrap();
        (default_id, second_id)
    };

    let call = |method: &'static str, query: &'static str, body: String| {
        let app = Arc::clone(&app);
        async move {
            app.handle(Incoming {
                method,
                path: "/api/sidebar-sections",
                query,
                last_event_id: None,
                viewer: Viewer::All,
                is_admin: true,
                is_paired_session: false,
                companion: false,
                actor_key: None,
                sender: None,
                session_id: None,
                session_live: None,
                authorization: None,
                content_type: Some("application/json".to_owned()),
                content_length: None,
                range: None,
                if_none_match: None,
                companion_device: None,
                has_origin: false,
                is_same_origin: true,
                is_service: false,
                companion_device_header: None,
                computer_secret: None,
                body: body.as_bytes(),
                body_too_large: false,
            })
            .await
        }
    };

    // Initial GET -> empty.
    match call("GET", "", String::new()).await {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"sections":[]}"#),
        _ => panic!("expected 200 on GET /api/sidebar-sections"),
    }

    // Create Ops with second bot -> default bot (Chief in General, inChargeOfEvery([])) gets
    // Ops granted in `managedSections`!
    match call(
        "POST",
        "",
        json!({ "name": "Ops", "botIds": [second_id] }).to_string(),
    )
    .await
    {
        Answer::Json(200, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["section"], "Ops");
            assert_eq!(v["sections"], json!(["Ops"]));
            assert_eq!(v["bots"][0]["section"], "Ops");
        }
        _ => panic!("expected 200 on POST /api/sidebar-sections"),
    }
    {
        let store = app.store();
        let chief = store.bot(&default_id).unwrap();
        assert_eq!(chief["managedSections"], json!(["Ops"]));
    }

    // Rename Ops -> Platform; both bot.section and chief.managedSections update.
    match call(
        "PATCH",
        "section=Ops",
        json!({ "name": "Platform" }).to_string(),
    )
    .await
    {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"sections":["Platform"]}"#),
        _ => panic!("expected 200 on PATCH /api/sidebar-sections"),
    }
    {
        let store = app.store();
        assert_eq!(store.bot(&second_id).unwrap()["section"], "Platform");
        assert_eq!(
            store.bot(&default_id).unwrap()["managedSections"],
            json!(["Platform"])
        );
    }

    // PUT membership change: removing a bot not in Platform returns 409 membershipChanged.
    match call(
        "PUT",
        "section=Platform",
        json!({ "addBotIds": [], "removeBotIds": [default_id] }).to_string(),
    )
    .await
    {
        Answer::Json(409, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["errorKey"], "serverError.department.membershipChanged");
        }
        _ => panic!("expected 409 membershipChanged"),
    }

    // Moving hidden defaultBot into Platform triggers `reshowWhenMoved` -> sidebarHidden: false.
    match call(
        "PUT",
        "section=Platform",
        json!({ "addBotIds": [default_id], "removeBotIds": [second_id] }).to_string(),
    )
    .await
    {
        Answer::Json(200, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            let bots = v["bots"].as_array().unwrap();
            let def = bots.iter().find(|b| b["id"] == default_id).unwrap();
            assert_eq!(def["section"], "Platform");
            assert_eq!(def["sidebarHidden"], false);
        }
        _ => panic!("expected 200 on PUT /api/sidebar-sections"),
    }

    // Make second_id Chief in General -> deleting Platform now hits generalChief 409!
    {
        let mut store = app.store();
        store
            .patch_bot(&second_id, &crate::js::obj(json!({ "chiefOfStaff": true })))
            .unwrap();
    }
    match call("DELETE", "section=Platform", String::new()).await {
        Answer::Json(409, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["errorKey"], "serverError.department.generalChief");
        }
        _ => panic!("expected 409 generalChief on DELETE"),
    }

    // Take crown off second_id -> DELETE Platform succeeds and clears section + managedSections.
    {
        let mut store = app.store();
        store
            .patch_bot(
                &second_id,
                &crate::js::obj(json!({ "chiefOfStaff": false })),
            )
            .unwrap();
    }
    match call("DELETE", "section=Platform", String::new()).await {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"sections":[]}"#),
        _ => panic!("expected 200 on DELETE /api/sidebar-sections"),
    }
    {
        let store = app.store();
        assert!(
            store.bot(&default_id).unwrap().get("section").is_none()
                || crate::js::is_undefined(&store.bot(&default_id).unwrap()["section"])
        );
        assert_eq!(
            store.bot(&default_id).unwrap()["managedSections"],
            json!([])
        );
    }

    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f47_move_freeze_routes_freeze_refusals_companion_410_unfreeze_and_forget() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (app, dir) = place();
    let restarted = Arc::new(AtomicBool::new(false));
    let restarted_cb = Arc::clone(&restarted);
    app.set_on_restart(Arc::new(move || {
        restarted_cb.store(true, Ordering::SeqCst);
    }));

    let call = |method: &'static str,
                path: &'static str,
                is_paired: bool,
                companion_device: Option<String>,
                body: &'static [u8]| {
        let app = Arc::clone(&app);
        async move {
            app.handle(Incoming {
                method,
                path,
                query: "",
                last_event_id: None,
                viewer: Viewer::All,
                is_admin: true,
                is_paired_session: is_paired,
                companion: companion_device.is_some(),
                actor_key: None,
                sender: None,
                session_id: None,
                session_live: None,
                authorization: None,
                content_type: Some("application/json".to_owned()),
                content_length: None,
                range: None,
                if_none_match: None,
                companion_device,
                has_origin: false,
                is_same_origin: true,
                is_service: false,
                companion_device_header: None,
                computer_secret: None,
                body,
                body_too_large: false,
            })
            .await
        }
    };

    // Paired admin session gets 403 on /api/move/freeze and /api/move/forget.
    match call("GET", "/api/move/freeze", true, None, b"").await {
        Answer::Json(403, raw) => assert!(raw.contains("Only OpenMausBot on this computer")),
        _ => panic!("expected 403 for paired session on GET /api/move/freeze"),
    }
    match call("POST", "/api/move/forget", true, None, b"{}").await {
        Answer::Json(403, raw) => assert!(raw.contains("Only OpenMausBot on this computer")),
        _ => panic!("expected 403 for paired session on POST /api/move/forget"),
    }

    // Wrong methods -> 405.
    match call("PATCH", "/api/move/freeze", false, None, b"{}").await {
        Answer::Json(405, raw) => assert!(raw.contains("method not allowed")),
        _ => panic!("expected 405 on PATCH /api/move/freeze"),
    }
    match call("GET", "/api/move/forget", false, None, b"").await {
        Answer::Json(405, raw) => assert!(raw.contains("method not allowed")),
        _ => panic!("expected 405 on GET /api/move/forget"),
    }

    // Body > 4096 bytes -> 413.
    let big: &'static [u8] = Box::leak(vec![b' '; 5000].into_boxed_slice());
    match call("POST", "/api/move/freeze", false, None, big).await {
        Answer::Json(413, raw) => assert!(raw.contains("body too large")),
        _ => panic!("expected 413 on oversized POST /api/move/freeze"),
    }

    // Freeze with cloud + place writes moved.json (mode 0600).
    match call(
        "POST",
        "/api/move/freeze",
        false,
        None,
        br#"{"cloud":"https://home.example.test","place":"Studio Mac"}"#,
    )
    .await
    {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"frozen":true}"#),
        _ => panic!("expected 200 on POST /api/move/freeze"),
    }
    assert!(dir.join("moved.json").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("moved.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // GET /api/move/freeze reports frozen, cloud, and place.
    match call("GET", "/api/move/freeze", false, None, b"").await {
        Answer::Json(200, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["frozen"], true);
            assert_eq!(v["cloud"], "https://home.example.test");
            assert_eq!(v["place"], "Studio Mac");
        }
        _ => panic!("expected 200 on GET /api/move/freeze"),
    }

    // Frozen server refuses writes with 409 code="moved", allows reads.
    match call("POST", "/api/bots", false, None, br#"{"name":"Blocked"}"#).await {
        Answer::Json(409, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["code"], "moved");
            assert_eq!(v["error"], "This bot lives on Studio Mac now.");
        }
        _ => panic!("expected 409 moved on POST /api/bots"),
    }
    match call(
        "POST",
        "/api/sidebar-sections",
        false,
        None,
        br#"{"name":"Blocked","botIds":[]}"#,
    )
    .await
    {
        Answer::Json(409, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["code"], "moved");
        }
        _ => panic!("expected 409 moved on POST /api/sidebar-sections"),
    }
    assert!(matches!(
        call("GET", "/api/bots", false, None, b"").await,
        Answer::Json(200, _)
    ));

    // Companion phone gets 410 home_moved on any route (including GET).
    match call("GET", "/api/bots", false, Some("phone-1".to_owned()), b"").await {
        Answer::Json(410, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["code"], "home_moved");
            assert_eq!(v["place"], "Studio Mac");
        }
        _ => panic!("expected 410 home_moved for companion device"),
    }

    // DELETE /api/move/freeze with automations:"off" lifts freeze and deletes moved.json.
    match call(
        "DELETE",
        "/api/move/freeze",
        false,
        None,
        br#"{"automations":"off"}"#,
    )
    .await
    {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"frozen":false}"#),
        _ => panic!("expected 200 on DELETE /api/move/freeze"),
    }
    assert!(!dir.join("moved.json").exists());
    // Writes work again.
    assert!(matches!(
        call(
            "POST",
            "/api/sidebar-sections",
            false,
            None,
            br#"{"name":"Unfrozen","botIds":[]}"#,
        )
        .await,
        Answer::Json(200, _)
    ));

    // Freeze again, then POST /api/move/forget deletes workspace copy (keeping moved.json) and triggers restart.
    assert!(matches!(
        call("POST", "/api/move/freeze", false, None, b"{}").await,
        Answer::Json(200, _)
    ));
    match call("POST", "/api/move/forget", false, None, b"{}").await {
        Answer::Json(200, raw) => assert_eq!(raw, r#"{"forgot":true}"#),
        _ => panic!("expected 200 on POST /api/move/forget"),
    }
    assert!(restarted.load(Ordering::SeqCst));
    assert!(dir.join("moved.json").exists());
    assert!(!dir.join("bots.json").exists());

    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f16_team_context_routes_lifecycle_conflicts_428_and_redaction() {
    let (app, dir) = place();
    crate::section_context::ensure_sections(&dir, &[Some("Alpha")]).unwrap();

    let call = |method: &'static str, path: &'static str, query: &'static str, body: String| {
        let app = Arc::clone(&app);
        async move {
            app.handle(Incoming {
                method,
                path,
                query,
                last_event_id: None,
                viewer: Viewer::All,
                is_admin: true,
                is_paired_session: false,
                companion: false,
                actor_key: None,
                sender: None,
                session_id: None,
                session_live: None,
                authorization: None,
                content_type: Some("application/json".to_owned()),
                content_length: None,
                range: None,
                if_none_match: None,
                companion_device: None,
                has_origin: false,
                is_same_origin: true,
                is_service: false,
                companion_device_header: None,
                computer_secret: None,
                body: body.as_bytes(),
                body_too_large: false,
            })
            .await
        }
    };

    // Section context: missing param 400, missing dept 404, 24KB cap 400, PUT & GET 200, clear 200.
    match call("GET", "/api/section-context", "", String::new()).await {
        Answer::Json(400, raw) => assert!(raw.contains("section is required")),
        _ => panic!("expected 400 without section param"),
    }
    match call(
        "GET",
        "/api/section-context",
        "section=Missing",
        String::new(),
    )
    .await
    {
        Answer::Json(404, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["errorKey"], "serverError.department.missing");
        }
        _ => panic!("expected 404 missing department"),
    }
    match call(
        "PUT",
        "/api/section-context",
        "section=Alpha",
        json!({ "text": "x".repeat(24_001) }).to_string(),
    )
    .await
    {
        Answer::Json(400, raw) => assert!(raw.contains("capped at 24KB")),
        _ => panic!("expected 400 over 24KB"),
    }
    match call(
        "PUT",
        "/api/section-context",
        "section=Alpha",
        json!({ "text": "Alpha shared brief." }).to_string(),
    )
    .await
    {
        Answer::Json(200, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["ok"], true);
            assert_eq!(v["text"], "Alpha shared brief.");
            assert_eq!(v["maxBytes"], 24_000);
        }
        _ => panic!("expected 200 on PUT section-context"),
    }

    // Team memory: missing section 400, unknown dept 404, POST with secret redaction 201, duplicate 409.
    match call("GET", "/api/team-memory", "", String::new()).await {
        Answer::Json(400, raw) => assert!(raw.contains("section is required")),
        _ => panic!("expected 400 on GET team-memory without section"),
    }
    match call("GET", "/api/team-memory", "section=Missing", String::new()).await {
        Answer::Json(404, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["errorKey"], "serverError.department.notFound");
        }
        _ => panic!("expected 404 on GET team-memory unknown section"),
    }
    let (entry_id, rev) = match call(
        "POST",
        "/api/team-memory",
        "section=Alpha",
        json!({
            "kind": "decision",
            "name": "Deploy Rule",
            "detail": "Use secret sk-ant-abcdefghijklmnop1234 safely.",
            "aliases": ["Ship Rule"]
        })
        .to_string(),
    )
    .await
    {
        Answer::Json(201, raw) => {
            assert!(!raw.contains("sk-ant-abcdefghijklmnop1234"));
            let v: Value = serde_json::from_str(&raw).unwrap();
            let entry = &v["entries"][0];
            assert_eq!(entry["status"], "accepted");
            assert_eq!(v["loadedIds"], json!([entry["id"]]));
            (
                entry["id"].as_str().unwrap().to_owned(),
                entry["revision"].as_str().unwrap().to_owned(),
            )
        }
        _ => panic!("expected 201 on POST team-memory"),
    };
    match call(
        "POST",
        "/api/team-memory",
        "section=Alpha",
        json!({ "kind": "decision", "name": "Deploy Rule", "detail": "dup" }).to_string(),
    )
    .await
    {
        Answer::Json(409, raw) => assert!(raw.contains("already exists")),
        _ => panic!("expected 409 on duplicate team-memory POST"),
    }

    // PATCH: missing expectedRevision -> 428; stale -> 409; valid -> 200 with updated revision.
    let item_path: &'static str =
        Box::leak(format!("/api/team-memory/{entry_id}").into_boxed_str());
    match call(
        "PATCH",
        item_path,
        "section=Alpha",
        json!({ "pinned": true }).to_string(),
    )
    .await
    {
        Answer::Json(428, raw) => assert!(raw.contains("expectedRevision")),
        _ => panic!("expected 428 without expectedRevision"),
    }
    match call(
        "PATCH",
        item_path,
        "section=Alpha",
        json!({ "expectedRevision": "stale", "pinned": true }).to_string(),
    )
    .await
    {
        Answer::Json(409, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["errorKey"], "serverError.department.memoryChanged");
        }
        _ => panic!("expected 409 on stale revision"),
    }
    let rev2 = match call(
        "PATCH",
        item_path,
        "section=Alpha",
        json!({ "expectedRevision": rev, "pinned": true, "detail": "Updated." }).to_string(),
    )
    .await
    {
        Answer::Json(200, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["entries"][0]["pinned"], true);
            v["entries"][0]["revision"].as_str().unwrap().to_owned()
        }
        _ => panic!("expected 200 on valid PATCH"),
    };

    // DELETE: missing revision -> 428; valid -> 200.
    match call("DELETE", item_path, "section=Alpha", String::new()).await {
        Answer::Json(428, _) => {}
        _ => panic!("expected 428 on DELETE without revision"),
    }
    let del_query: &'static str =
        Box::leak(format!("section=Alpha&revision={rev2}").into_boxed_str());
    match call("DELETE", item_path, del_query, String::new()).await {
        Answer::Json(200, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["entries"], json!([]));
        }
        _ => panic!("expected 200 on valid DELETE"),
    }

    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f06_bot_settings_and_crud_routes_cover_success_refusal_and_f15_boundary() {
    let (app, dir) = place();
    let call_raw = |method: &str,
                    path: &str,
                    query: &str,
                    body: String,
                    is_paired_session: bool,
                    is_admin: bool,
                    companion: bool| {
        let app = app.clone();
        let method = method.to_owned();
        let path = path.to_owned();
        let query = query.to_owned();
        async move {
            let bytes = body.into_bytes();
            let req = Incoming {
                method: &method,
                path: &path,
                query: &query,
                last_event_id: None,
                viewer: if is_paired_session && !is_admin {
                    Viewer::Member {
                        email: Some("member@example.test".into()),
                    }
                } else {
                    Viewer::All
                },
                is_paired_session,
                is_admin,
                companion,
                actor_key: None,
                sender: None,
                session_id: None,
                session_live: None,
                authorization: None,
                content_type: Some("application/json".to_owned()),
                content_length: None,
                range: None,
                computer_secret: None,
                if_none_match: None,
                companion_device: None,
                has_origin: false,
                is_same_origin: true,
                is_service: false,
                companion_device_header: None,
                body: &bytes,
                body_too_large: false,
            };
            app.handle(req).await
        }
    };

    // 1. GET /api/bot-defaults (normal 200, checker=1 -> 501 F15 boundary).
    match call_raw(
        "GET",
        "/api/bot-defaults",
        "",
        String::new(),
        false,
        true,
        false,
    )
    .await
    {
        Answer::Json(200, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert!(v.get("modelSelection").is_some());
            assert!(v.get("defaults").is_some());
            assert!(v.get("suggestedName").is_some());
        }
        _ => panic!("expected 200 on GET /api/bot-defaults"),
    }
    match call_raw(
        "GET",
        "/api/bot-defaults",
        "checker=1",
        String::new(),
        false,
        true,
        false,
    )
    .await
    {
        Answer::NotPorted(_) => {}
        _ => panic!("expected NotPorted on checker=1"),
    }

    // 2. POST /api/bots with keptBotIds + settings + section + approvalMode + cwd.
    let kept_id = "kept-bot-0001";
    let kept_thread = "kept-thr-0001";
    let (status, made) = call(
        &app,
        "POST",
        "/api/bots",
        &json!({
            "id": kept_id,
            "threadId": kept_thread,
            "name": "F06 Bot",
            "section": "Alpha",
            "settings": {
                "soul": "Be concise and exact.",
                "approvalMode": "ask",
                "computer": "off",
                "alwaysAllow": ["Bash"],
                "voiceNotes": false
            }
        })
        .to_string(),
    )
    .await;
    assert_eq!(status, 201, "create F06 bot: {made}");
    assert_eq!(made["bot"]["id"], kept_id);
    assert_eq!(made["bot"]["threadId"], kept_thread);
    assert_eq!(made["bot"]["section"], "Alpha");
    assert_eq!(made["bot"]["soul"], "Be concise and exact.");
    assert_eq!(made["bot"]["computer"], "off");
    assert_eq!(made["bot"]["approvalMode"], "ask");
    assert_eq!(made["bot"]["alwaysAllow"], json!(["Bash"]));

    // Duplicate kept id -> 409; link- prefix -> 400.
    let (dup_status, _) = call(
        &app,
        "POST",
        "/api/bots",
        &json!({ "id": kept_id, "name": "Dup" }).to_string(),
    )
    .await;
    assert_eq!(dup_status, 409);
    let (link_status, _) = call(
        &app,
        "POST",
        "/api/bots",
        &json!({ "id": "link-other-1234", "name": "Bad" }).to_string(),
    )
    .await;
    assert_eq!(link_status, 400);

    // 3. PUT /api/bots/order (reorder bots, hidden bot 400 for paired client, invalid 400).
    let (_, made2) = call(
        &app,
        "POST",
        "/api/bots",
        r#"{"name":"Second Bot","visibility":"admins"}"#,
    )
    .await;
    let bot2_id = made2["bot"]["id"].as_str().unwrap().to_owned();
    match call_raw(
        "PUT",
        "/api/bots/order",
        "",
        json!({ "botIds": [bot2_id, kept_id] }).to_string(),
        true,
        false,
        false,
    )
    .await
    {
        Answer::Json(400, raw) => assert!(raw.contains("unknown bot"), "got {raw}"),
        _ => panic!("expected 400 unknown bot for paired client ordering hidden bot"),
    }
    let (ord_status, ord_body) = call(
        &app,
        "PUT",
        "/api/bots/order",
        &json!({ "botIds": [bot2_id, kept_id] }).to_string(),
    )
    .await;
    assert_eq!(ord_status, 200, "order: {ord_body}");
    let ids = ord_body["botIds"].as_array().unwrap();
    assert!(ids.iter().position(|x| x == &bot2_id) < ids.iter().position(|x| x == kept_id));

    // 4. PATCH /api/bots/{id}/profile + GET/PUT /api/bots/{id}/soul (expectedRevision 409) + history + rollback.
    let profile_path = format!("/api/bots/{kept_id}/profile");
    let (p_status, p_body) = call(
        &app,
        "PATCH",
        &profile_path,
        &json!({
            "title": "Release engineer",
            "soul": "Write crisp release notes.",
            "replyStyle": "conversational",
            "notifications": false
        })
        .to_string(),
    )
    .await;
    assert_eq!(p_status, 200, "profile patch: {p_body}");
    assert_eq!(p_body["bot"]["title"], "Release engineer");
    assert_eq!(p_body["bot"]["soul"], "Write crisp release notes.");

    let soul_path = format!("/api/bots/{kept_id}/soul");
    let (s0_status, s0_body) = call(&app, "GET", &soul_path, "").await;
    assert_eq!(s0_status, 200, "get soul: {s0_body}");
    assert_eq!(s0_body["soul"], "Write crisp release notes.");
    assert_eq!(s0_body["drift"], false);
    let rev = s0_body["revision"].as_str().unwrap().to_owned();

    // History + rollback (stale revision -> 409, valid -> 200).
    let (h_status, h_body) = call(&app, "GET", &format!("/api/bots/{kept_id}/history"), "").await;
    assert_eq!(h_status, 200, "history: {h_body}");
    let rows = h_body["rows"].as_array().unwrap();
    let soul_row = rows
        .iter()
        .find(|r| r["field"] == "soul")
        .expect("soul history row");
    let soul_row_id = soul_row["id"].as_str().unwrap().to_owned();
    let (stale_rb, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{kept_id}/history/rollback"),
        &json!({ "expectedRevision": "wrong-rev", "id": soul_row_id }).to_string(),
    )
    .await;
    assert_eq!(stale_rb, 409);
    let (rb_status, rb_body) = call(
        &app,
        "POST",
        &format!("/api/bots/{kept_id}/history/rollback"),
        &json!({ "expectedRevision": rev, "id": soul_row_id }).to_string(),
    )
    .await;
    assert_eq!(rb_status, 200, "rollback: {rb_body}");
    assert_eq!(rb_body["bot"]["soul"], "Be concise and exact.");

    // 5. Soul drift, apply-file, discard-file.
    let (_, s_after_rb) = call(&app, "GET", &soul_path, "").await;
    let rev2 = s_after_rb["revision"].as_str().unwrap().to_owned();
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/bots/{kept_id}/soul/apply-file"),
            &json!({ "expectedRevision": rev2, "fileText": "Be concise and exact." }).to_string(),
        )
        .await
        .0,
        409
    );
    let soul_file = dir.join("bots").join(kept_id).join("SOUL.md");
    std::fs::write(&soul_file, "Edited on disk.\n").unwrap();
    let (d1_status, d1_body) = call(&app, "GET", &soul_path, "").await;
    assert_eq!(d1_status, 200);
    assert_eq!(d1_body["drift"], true);
    let file_text = d1_body["fileText"].as_str().unwrap().to_owned();
    let (ap_status, ap_body) = call(
        &app,
        "POST",
        &format!("/api/bots/{kept_id}/soul/apply-file"),
        &json!({ "expectedRevision": rev2, "fileText": file_text }).to_string(),
    )
    .await;
    assert_eq!(ap_status, 200, "apply-file: {ap_body}");
    assert_eq!(ap_body["bot"]["soul"], "Edited on disk.\n");
    let (_, s_after_ap) = call(&app, "GET", &soul_path, "").await;
    let rev3 = s_after_ap["revision"].as_str().unwrap().to_owned();
    std::fs::write(&soul_file, "Discard me.\n").unwrap();
    let (ds_status, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{kept_id}/soul/discard-file"),
        &json!({ "expectedRevision": rev3, "fileText": "Discard me.\n" }).to_string(),
    )
    .await;
    assert_eq!(ds_status, 200);
    assert_eq!(
        std::fs::read_to_string(&soul_file).unwrap(),
        "Edited on disk.\n"
    );

    // 6. Command allowlist (all 6 method/path combos + companion/client 403).
    let allow_path = format!("/api/bots/{kept_id}/command-allowlist");
    let (al_get, al_body) = call(&app, "GET", &allow_path, "").await;
    assert_eq!(al_get, 200, "allowlist GET: {al_body}");
    assert_eq!(al_body["supported"], true);
    assert_eq!(al_body["rules"], json!([]));
    // Unsupported combos -> 405.
    assert_eq!(call(&app, "DELETE", &allow_path, "").await.0, 405);
    let (al_post, al_post_body) = call(
        &app,
        "POST",
        &allow_path,
        &json!({
            "command": "git status",
            "cwd": dir.to_string_lossy(),
            "providerInstanceId": "claude"
        })
        .to_string(),
    )
    .await;
    assert_eq!(al_post, 200, "allowlist POST: {al_post_body}");
    let rule_id = al_post_body["rules"][0]["id"].as_str().unwrap().to_owned();
    let rule_path = format!("{allow_path}/{rule_id}");
    assert_eq!(call(&app, "GET", &rule_path, "").await.0, 405);
    assert_eq!(call(&app, "POST", &rule_path, "{}").await.0, 405);
    match call_raw("GET", &allow_path, "", String::new(), true, false, false).await {
        Answer::Json(403, _) => {}
        _ => panic!("expected 403 for non-admin paired allowlist"),
    }
    let (al_del, al_del_body) = call(&app, "DELETE", &rule_path, "").await;
    assert_eq!(al_del, 200, "allowlist DELETE: {al_del_body}");
    assert_eq!(al_del_body["rules"], json!([]));

    // 7. Overview, system-prompt, always-allow (400/409 without pending card), read, local-computer/interrupt.
    let (ov_status, ov_body) =
        call(&app, "GET", &format!("/api/bots/{kept_id}/overview"), "").await;
    assert_eq!(ov_status, 200, "overview: {ov_body}");
    assert_eq!(ov_body["who"]["name"], "F06 Bot");
    let (sp_status, sp_body) = call(
        &app,
        "GET",
        &format!("/api/bots/{kept_id}/system-prompt"),
        "",
    )
    .await;
    assert_eq!(sp_status, 200, "system-prompt: {sp_body}");
    assert!(sp_body["totalBytes"].as_u64().unwrap() > 0);
    assert!(
        sp_body["sections"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/bots/{kept_id}/always-allow"),
            r#"{}"#
        )
        .await
        .0,
        400
    );
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/api/bots/{kept_id}/always-allow"),
            r#"{"allowKey":"Read"}"#
        )
        .await
        .0,
        409
    );
    let (rd_status, rd_body) = call(&app, "POST", &format!("/api/bots/{kept_id}/read"), "").await;
    assert_eq!(rd_status, 200, "read: {rd_body}");
    assert_eq!(rd_body["bot"]["id"], kept_id);
    assert_eq!(
        call(&app, "POST", "/api/local-computer/interrupt", "{}")
            .await
            .0,
        415
    );
    match call_raw(
        "POST",
        "/api/local-computer/interrupt",
        "",
        "{}".to_owned(),
        false,
        true,
        false,
    )
    .await
    {
        Answer::Json(200, raw) => {
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["ok"], true);
        }
        _ => panic!("expected 200 on POST /api/local-computer/interrupt with json content-type"),
    }

    // 8. Bot presets list & file preset delete (plus 409 on org preset delete).
    let preset_dir = dir.join("org-library");
    std::fs::create_dir_all(&preset_dir).unwrap();
    std::fs::write(
        preset_dir.join("presets.json"),
        json!({
            "version": 1,
            "presets": [
                {
                    "id": "test-preset",
                    "source": "file",
                    "installId": "inst-1",
                    "packageId": "pkg-1",
                    "packageName": "Test Pack",
                    "release": "1.0.0",
                    "key": "helper",
                    "name": "Test Preset",
                    "bot": { "name": "Test Preset", "title": "Helper" },
                    "addedAt": 1790000000000i64
                },
                {
                    "id": "org-preset",
                    "source": "org",
                    "installId": "inst-2",
                    "packageId": "pkg-2",
                    "packageName": "Org Pack",
                    "release": "1.0.0",
                    "key": "orghelper",
                    "name": "Org Preset",
                    "bot": { "name": "Org Preset" },
                    "addedAt": 1790000000001i64
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let (pr_status, pr_body) = call(&app, "GET", "/api/bot-presets", "").await;
    assert_eq!(pr_status, 200);
    assert!(
        pr_body["presets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "test-preset")
    );
    assert_eq!(
        call(&app, "DELETE", "/api/bot-presets/org-preset", "")
            .await
            .0,
        409
    );
    let (prd_status, prd_body) = call(&app, "DELETE", "/api/bot-presets/test-preset", "").await;
    assert_eq!(prd_status, 200, "delete preset: {prd_body}");
    assert_eq!(prd_body["ok"], true);
    assert_eq!(
        call(&app, "DELETE", "/api/bot-presets/test-preset", "")
            .await
            .0,
        404
    );

    // 9. PATCH /api/bots/{id} modelSelection (configured instance -> 200, unknown instance -> 501 F15).
    let (ms_status, ms_body) = call(
        &app,
        "PATCH",
        &format!("/api/bots/{kept_id}"),
        &json!({
            "modelSelection": { "instanceId": "claude", "model": "claude-opus-4-6" }
        })
        .to_string(),
    )
    .await;
    assert_eq!(ms_status, 200, "modelSelection patch: {ms_body}");
    assert_eq!(ms_body["bot"]["modelSelection"]["model"], "claude-opus-4-6");
    let (unk_status, _) = call(
        &app,
        "PATCH",
        &format!("/api/bots/{kept_id}"),
        &json!({
            "modelSelection": { "instanceId": "openai-missing", "model": "gpt-5" }
        })
        .to_string(),
    )
    .await;
    assert_eq!(unk_status, 501);

    // 10. POST/PATCH /api/bots/{id}/tasks with F06 fields (cwd, approvalMode, surface, modelSelection).
    let (tk_status, tk_body) = call(
        &app,
        "POST",
        &format!("/api/bots/{kept_id}/tasks"),
        &json!({ "title": "Folder Task", "approvalMode": "ask", "cwd": dir.to_string_lossy() })
            .to_string(),
    )
    .await;
    assert_eq!(tk_status, 201, "create task with cwd: {tk_body}");
    let new_tid = tk_body["task"]["threadId"].as_str().unwrap().to_owned();
    let (tkp_status, tkp_body) = call(
        &app,
        "PATCH",
        &format!("/api/bots/{kept_id}/tasks/{new_tid}"),
        &json!({
            "surface": "local",
            "approvalMode": "ask",
            "modelSelection": { "instanceId": "claude", "model": "claude-sonnet-4-6" }
        })
        .to_string(),
    )
    .await;
    assert_eq!(tkp_status, 200, "patch task: {tkp_body}");
    assert_eq!(tkp_body["task"]["surface"], "local");
    assert_eq!(
        tkp_body["task"]["modelSelection"]["model"],
        "claude-sonnet-4-6"
    );

    // 11. DELETE /api/bots/{id} cleans command-allowlist rules for that bot.
    let (al2_status, _) = call(
        &app,
        "POST",
        &allow_path,
        &json!({
            "command": "ls -la",
            "cwd": dir.to_string_lossy(),
            "providerInstanceId": "claude"
        })
        .to_string(),
    )
    .await;
    assert_eq!(al2_status, 200);
    let (del_status, _) = call(&app, "DELETE", &format!("/api/bots/{kept_id}"), "").await;
    assert_eq!(del_status, 200);
    let raw_allow = std::fs::read_to_string(dir.join("command-allowlist.json")).unwrap_or_default();
    assert!(!raw_allow.contains(kept_id));

    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f05_app_settings_config_timezone_window_prefs_and_banner_routes() {
    let dir = std::env::temp_dir().join(format!("orb-f05-settings-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.json"),
        serde_json::to_string_pretty(&json!({
            "instances": {
                "claude": {
                    "driver": "claudeAgent",
                    "config": { "cli": "/x/fake-claude-cli.ts" }
                }
            },
            "browserProfiles": [
                { "id": "work", "name": "Work", "partitionId": "work-legacy" }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let mut env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
    if let Ok(oracle) = std::env::var("OMB_ORACLE_DIR") {
        env.insert("OMB_ORACLE_DIR".to_owned(), oracle);
    }
    let settings = crate::config::Settings::load(&dir, &env).expect("settings");
    let app = App::open(settings).expect("app");

    let call_raw = |method: &str,
                    path: &str,
                    query: &str,
                    body: Vec<u8>,
                    is_admin: bool,
                    if_none_match: Option<String>,
                    content_length: Option<String>| {
        let app = app.clone();
        let method = method.to_owned();
        let path = path.to_owned();
        let query = query.to_owned();
        async move {
            let req = Incoming {
                method: &method,
                path: &path,
                query: &query,
                last_event_id: None,
                viewer: if is_admin {
                    Viewer::All
                } else {
                    Viewer::Member {
                        email: Some("member@example.test".into()),
                    }
                },
                is_paired_session: !is_admin,
                is_admin,
                companion: false,
                actor_key: None,
                sender: None,
                session_id: None,
                session_live: None,
                authorization: None,
                content_type: Some("application/json".to_owned()),
                content_length,
                range: None,
                computer_secret: None,
                if_none_match,
                companion_device: None,
                has_origin: false,
                is_same_origin: true,
                is_service: false,
                companion_device_header: None,
                body: &body,
                body_too_large: false,
            };
            app.handle(req).await
        }
    };

    // 1. GET /api/time-zone & PUT /api/time-zone
    match call_raw("GET", "/api/time-zone", "", Vec::new(), true, None, None).await {
        Answer::Json(200, text) => {
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v, json!({ "timeZone": "UTC", "adopts": false }));
        }
        _ => panic!("unexpected GET /api/time-zone"),
    }
    match call_raw(
        "PUT",
        "/api/time-zone",
        "",
        b"{}".to_vec(),
        true,
        None,
        None,
    )
    .await
    {
        Answer::Json(409, text) => {
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["error"], "This computer tells time in its own time zone.");
        }
        _ => panic!("unexpected PUT /api/time-zone"),
    }

    // 2. PUT /api/window-prefs (403 non-admin, 400 bad shape, 200 ok)
    match call_raw(
        "PUT",
        "/api/window-prefs",
        "",
        br#"{"values":{}}"#.to_vec(),
        false,
        None,
        None,
    )
    .await
    {
        Answer::Json(403, _) => {}
        _ => panic!("expected 403 on non-admin window-prefs"),
    }
    match call_raw(
        "PUT",
        "/api/window-prefs",
        "",
        br#"{"values":[],"extra":1}"#.to_vec(),
        true,
        None,
        None,
    )
    .await
    {
        Answer::Json(400, _) => {}
        _ => panic!("expected 400 on bad window-prefs"),
    }
    match call_raw(
        "PUT",
        "/api/window-prefs",
        "",
        br#"{"values":{"appearance.skin":"midnight","general.notificationSounds":true}}"#.to_vec(),
        true,
        None,
        None,
    )
    .await
    {
        Answer::Json(200, text) => assert_eq!(text, r#"{"ok":true}"#),
        _ => panic!("expected 200 on window-prefs"),
    }

    // 3. PATCH /api/config: nothing to save, K007 usageCaps validation, valid patch + client redaction
    match call_raw(
        "PATCH",
        "/api/config",
        "",
        br#"{"invalidReplayField":true}"#.to_vec(),
        true,
        None,
        None,
    )
    .await
    {
        Answer::Json(400, text) => assert_eq!(text, r#"{"error":"nothing to save"}"#),
        _ => panic!("expected 400 nothing to save"),
    }
    match call_raw(
        "PATCH",
        "/api/config",
        "",
        br#"{"usageCaps":{"stops":"bad"}}"#.to_vec(),
        true,
        None,
        None,
    )
    .await
    {
        Answer::Json(400, text) => assert!(text.contains("usageCaps.stops")),
        _ => panic!("expected 400 on bad usageCaps"),
    }
    let patch_body = serde_json::to_vec(&json!({
        "profile": { "name": "Alice", "email": "alice@example.test", "aboutMe": "Runs tests." },
        "everyBotRules": "Be brief.",
        "computerName": "Lab Mac",
        "openai": { "key": "sk-test-secret-1234567890" },
        "usageCaps": { "stops": "unattended", "server": { "dailyUsd": 25 } },
        "features": { "showToolCalls": true, "autoRecall": false },
        "threads": { "maxConcurrentPerBot": 4, "eventLogRetentionDays": 30 },
        "newBots": { "effort": "high" }
    }))
    .unwrap();
    match call_raw("PATCH", "/api/config", "", patch_body, true, None, None).await {
        Answer::Json(200, text) => {
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["profile"]["name"], "Alice");
            assert_eq!(v["profile"]["email"], "alice@example.test");
            assert_eq!(v["everyBotRules"], "Be brief.");
            assert_eq!(v["openai"]["configured"], true);
            assert_eq!(v["openai"]["last4"], "7890");
            assert_eq!(v["features"]["showToolCalls"], true);
            assert_eq!(v["features"]["autoRecall"], false);
            assert_eq!(v["threads"]["maxConcurrentPerBot"], 4);
            assert_eq!(v["threads"]["eventLogRetentionDays"], 30);
            assert_eq!(v["newBots"]["effort"], "high");
        }
        _ => panic!("unexpected PATCH /api/config"),
    }

    // Verify client stripping on GET /api/config
    match call_raw("GET", "/api/config", "", Vec::new(), false, None, None).await {
        Answer::Json(200, text) => {
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["openai"]["configured"], true);
            assert!(v["openai"].get("last4").is_none());
            assert!(v.get("everyBotRules").is_none());
            assert_eq!(v["profile"]["name"], "Alice");
            assert_eq!(v["profile"]["email"], "");
            assert!(v["profile"].get("aboutMe").is_none());
            assert!(v["browserProfiles"][0].get("partitionId").is_none());
        }
        _ => panic!("unexpected client GET /api/config"),
    }

    // Verify backup file created
    let backups: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("config.json.bak.")
        })
        .collect();
    assert!(!backups.is_empty(), "expected config.json.bak.* backup");

    // Verify NotPorted boundaries (external verification & F15)
    match call_raw(
        "PATCH",
        "/api/config",
        "",
        br#"{"box":{"token":"boat_1234567890"}}"#.to_vec(),
        true,
        None,
        None,
    )
    .await
    {
        Answer::NotPorted(_) => {}
        _ => panic!("expected NotPorted on box.token"),
    }
    match call_raw(
        "PATCH",
        "/api/config",
        "",
        br#"{"automaticRecovery":{"enabled":true,"backup":{"instanceId":"claude","model":"claude-sonnet-5"}}}"#.to_vec(),
        true,
        None,
        None,
    )
    .await
    {
        Answer::NotPorted(_) => {}
        _ => panic!("expected NotPorted on automaticRecovery.enabled=true"),
    }

    // 4. Workspace banner lifecycle: 404 -> 415 -> 413 -> 200 PNG -> GET 200 & 304 -> 405 POST -> DELETE 200
    match call_raw(
        "GET",
        "/api/workspace/banner",
        "",
        Vec::new(),
        false,
        None,
        None,
    )
    .await
    {
        Answer::Json(404, _) => {}
        _ => panic!("expected 404 banner missing"),
    }
    match call_raw(
        "PUT",
        "/api/workspace/banner",
        "",
        b"not-an-image".to_vec(),
        true,
        None,
        None,
    )
    .await
    {
        Answer::Json(415, text) => {
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["refusal"], "format");
        }
        _ => panic!("expected 415 banner format"),
    }
    match call_raw(
        "PUT",
        "/api/workspace/banner",
        "",
        vec![0u8; 16],
        true,
        None,
        Some((crate::workspace_banner::BANNER_MAX_BYTES + 1).to_string()),
    )
    .await
    {
        Answer::Json(413, text) => {
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["refusal"], "size");
        }
        _ => panic!("expected 413 banner size"),
    }
    // Build minimal valid PNG with tEXt metadata chunk to verify stripping
    let mut png = vec![137u8, 80, 78, 71, 13, 10, 26, 10];
    let mut push_chunk = |kind: &[u8; 4], data: &[u8]| {
        png.extend_from_slice(&(data.len() as u32).to_be_bytes());
        png.extend_from_slice(kind);
        png.extend_from_slice(data);
        png.extend_from_slice(&[0u8; 4]);
    };
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&320u32.to_be_bytes());
    ihdr.extend_from_slice(&120u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_chunk(b"IHDR", &ihdr);
    push_chunk(b"tEXt", b"Author\0secret");
    push_chunk(b"IDAT", &[1, 2, 3]);
    push_chunk(b"IEND", &[]);

    let version = match call_raw("PUT", "/api/workspace/banner", "", png, true, None, None).await {
        Answer::Json(200, text) => {
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["banner"]["width"], 320);
            assert_eq!(v["banner"]["height"], 120);
            v["banner"]["version"].as_str().unwrap().to_owned()
        }
        _ => panic!("expected 200 banner upload"),
    };
    let etag = format!("\"{version}\"");
    match call_raw(
        "GET",
        "/api/workspace/banner",
        "",
        Vec::new(),
        false,
        None,
        None,
    )
    .await
    {
        Answer::Bytes {
            status: 200,
            headers,
            body,
        } => {
            assert!(!body.windows(4).any(|w| w == b"tEXt"));
            assert!(headers.iter().any(|(k, v)| k == "etag" && v == &etag));
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "content-security-policy" && v == "default-src 'none'")
            );
        }
        _ => panic!("expected 200 banner bytes"),
    }
    match call_raw(
        "GET",
        "/api/workspace/banner",
        "",
        Vec::new(),
        false,
        Some(etag),
        None,
    )
    .await
    {
        Answer::Bytes {
            status: 304, body, ..
        } => assert!(body.is_empty()),
        _ => panic!("expected 304 banner not modified"),
    }
    match call_raw(
        "POST",
        "/api/workspace/banner",
        "",
        Vec::new(),
        true,
        None,
        None,
    )
    .await
    {
        Answer::Json(405, text) => assert_eq!(text, r#"{"error":"Use GET, PUT or DELETE."}"#),
        _ => panic!("expected 405 on POST banner"),
    }
    match call_raw(
        "DELETE",
        "/api/workspace/banner",
        "",
        Vec::new(),
        true,
        None,
        None,
    )
    .await
    {
        Answer::Json(200, text) => assert_eq!(text, r#"{"banner":null}"#),
        _ => panic!("expected 200 on DELETE banner"),
    }

    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn c3_custom_folder_turn_takes_checkpoint_records_digest_files_releases_pin_and_cleans_on_delete()
 {
    let dir = std::env::temp_dir().join(format!("orb-c3-test-{}", uuid::Uuid::new_v4()));
    let custom_proj = dir.join("custom-proj");
    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&custom_proj).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::write(custom_proj.join("README.md"), "v1\n").unwrap();
    std::fs::write(custom_proj.join("obsolete.txt"), "old\n").unwrap();

    // Fixture CLI named `fake-claude-cli.ts` that edits/creates/deletes files in `process.cwd()`.
    let cli = bin_dir.join("fake-claude-cli.ts");
    std::fs::write(
        &cli,
        r#"
import { createInterface } from "node:readline";
import { unlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const args = process.argv.slice(2);
if (args.includes("--version")) { console.log("2.1.296 (Claude Code)"); process.exit(0); }
if (args.includes("--help")) { console.log("Usage: claude"); process.exit(0); }
const sIdx = args.indexOf("--session-id");
const rIdx = args.indexOf("--resume");
const sessionId = sIdx !== -1 ? args[sIdx + 1] : rIdx !== -1 ? args[rIdx + 1] : "S-C3";
const out = (o) => process.stdout.write(JSON.stringify(o) + "\n");
let n = 0;
const rl = createInterface({ input: process.stdin });
rl.on("line", (line) => {
  if (!line.trim()) return;
  n += 1;
  const msg = JSON.parse(line);
  const content = String(msg?.message?.content ?? "");
  out({ type: "system", subtype: "init", session_id: sessionId, model: "claude-sonnet-5", permissionMode: "bypassPermissions" });
  if (content.includes("EDIT_FILES")) {
    writeFileSync(join(process.cwd(), "README.md"), "v2\n");
    writeFileSync(join(process.cwd(), "added.txt"), "new\n");
    unlinkSync(join(process.cwd(), "obsolete.txt"));
  }
  const usage = { input_tokens: 10, cache_read_input_tokens: 2, output_tokens: 5 };
  out({ type: "assistant", message: { content: [{ type: "text", text: "Updated workspace files." }], usage } });
  out({ type: "result", is_error: false, stop_reason: "end_turn", total_cost_usd: 0.01 * n, usage });
});
"#,
    )
    .unwrap();

    std::fs::write(
        dir.join("config.json"),
        serde_json::to_string(&json!({
            "instances": {
                "claude": {
                    "driver": "claudeAgent",
                    "config": { "cli": cli.to_string_lossy() }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let mut env: HashMap<String, String> = std::env::vars().collect();
    env.insert("TZ".to_owned(), "UTC".to_owned());
    let app = App::open(Settings::load(&dir, &env).unwrap()).unwrap();

    // 1. Create a bot pinned to our custom project folder (`cwd != private_workspace`).
    let (status, made) = call(
        &app,
        "POST",
        "/api/bots",
        &json!({ "name": "C3 Bot", "settings": { "cwd": custom_proj.to_string_lossy() } })
            .to_string(),
    )
    .await;
    assert_eq!(status, 201);
    assert_eq!(made["bot"]["cwd"], json!(custom_proj.to_string_lossy()));
    let bot_id = made["bot"]["id"].as_str().unwrap().to_owned();
    let thread_id = made["bot"]["threadId"].as_str().unwrap().to_owned();

    // 2. Run a turn that modifies README.md, adds added.txt, and deletes obsolete.txt -> 202 (no 501!).
    let (send_status, send_body) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/messages"),
        &json!({ "text": "EDIT_FILES please", "threadId": thread_id }).to_string(),
    )
    .await;
    assert_eq!(
        send_status, 202,
        "custom folder turn must not return 501: {send_body}"
    );

    // Wait for digest.files to be patched AND pin to be released.
    let mut digest_msg: Option<Value> = None;
    for _ in 0..300 {
        let (gst, resp) = call(&app, "GET", &format!("/api/bots/{bot_id}"), "").await;
        assert_eq!(gst, 200);
        if let Some(found) = resp["bot"]["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m["kind"] == "digest" && m["digest"]["files"].is_object())
            .cloned()
        {
            let pins = app
                .checkpoints
                .folder_status(&bot_id, &custom_proj.to_string_lossy())
                .map(|s| s.held_pins)
                .unwrap_or(99);
            if pins == 0 {
                digest_msg = Some(found);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let digest_msg = digest_msg.expect("digest with checkpoint files and released pin");
    assert_eq!(
        digest_msg["digest"]["files"]["changed"],
        json!(["README.md"])
    );
    assert_eq!(digest_msg["digest"]["files"]["added"], json!(["added.txt"]));
    assert_eq!(
        digest_msg["digest"]["files"]["deleted"],
        json!(["obsolete.txt"])
    );
    let rendered = digest_msg["text"].as_str().unwrap();
    assert!(
        rendered.contains("files: changed README.md; added added.txt; deleted obsolete.txt"),
        "unexpected rendered digest: {rendered}"
    );

    // 3. Verify shadow repository exists under `<data_dir>/checkpoints/<bot_id>/...` and pin released.
    let folder_status = app
        .checkpoints
        .folder_status(&bot_id, &custom_proj.to_string_lossy())
        .expect("checkpoint folder status");
    assert!(folder_status.initialised);
    assert_eq!(folder_status.held_pins, 0);
    let bot_cp_dir = dir.join("checkpoints").join(&bot_id);
    assert!(
        folder_status
            .shadow
            .starts_with(&bot_cp_dir.to_string_lossy().into_owned()),
        "shadow {} should live under {}",
        folder_status.shadow,
        bot_cp_dir.display()
    );
    assert!(
        std::path::Path::new(&folder_status.shadow)
            .join(".git")
            .join("HEAD")
            .exists()
    );

    // 4. Forked thread sharing the parent's folder also runs cleanly (no 501).
    let (gst, bot_resp) = call(&app, "GET", &format!("/api/bots/{bot_id}"), "").await;
    assert_eq!(gst, 200);
    let first_user_id = bot_resp["bot"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "user")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (fork_st, fork_resp) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/tasks/{thread_id}/forks"),
        &json!({ "messageId": first_user_id }).to_string(),
    )
    .await;
    assert_eq!(fork_st, 201);
    let fork_id = fork_resp["task"]["threadId"].as_str().unwrap().to_owned();
    let (fork_send_st, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/messages"),
        &json!({ "text": "hello on fork", "threadId": fork_id }).to_string(),
    )
    .await;
    assert_eq!(fork_send_st, 202);
    for _ in 0..200 {
        let (_, bot_resp) = call(&app, "GET", &format!("/api/bots/{bot_id}"), "").await;
        let idle = bot_resp["bot"]["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["threadId"] == fork_id)
            .is_some_and(|t| t["busy"] == json!(false));
        let pins = app
            .checkpoints
            .folder_status(&bot_id, &custom_proj.to_string_lossy())
            .map(|s| s.held_pins)
            .unwrap_or(99);
        if idle && pins == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    // 5. Deleting the bot calls `checkpoints.quiet(bot_id)` and removes `<data_dir>/checkpoints/<bot_id>`.
    let (del_st, _) = call(&app, "DELETE", &format!("/api/bots/{bot_id}"), "").await;
    assert_eq!(del_st, 200);
    assert!(
        !bot_cp_dir.exists(),
        "bot checkpoint dir should be removed on delete_bot"
    );

    app.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn c4_below_full_approval_modes_argv_contract_switch_and_broker_respond_round_trip() {
    let dir = std::env::temp_dir().join(format!("orb-c4-test-{}", uuid::Uuid::new_v4()));
    let bin_dir = dir.join("bin");
    let launch_log = dir.join("launches.ndjson");
    std::fs::create_dir_all(&bin_dir).unwrap();

    // Fixture CLI named `fake-claude-cli.ts` that logs argv/pid on every turn and can send
    // permission asks directly over the live `ogb` broker Unix socket from `--mcp-config`.
    let cli = bin_dir.join("fake-claude-cli.ts");
    std::fs::write(
        &cli,
        r#"
import { createInterface } from "node:readline";
import { appendFileSync, readFileSync } from "node:fs";
import net from "node:net";

const args = process.argv.slice(2);
if (args.includes("--version")) { console.log("2.1.296 (Claude Code)"); process.exit(0); }
if (args.includes("--help")) { console.log("Usage: claude"); process.exit(0); }

const argAfter = (flag) => {
  const i = args.indexOf(flag);
  return i !== -1 ? args[i + 1] : null;
};
const sessionId = argAfter("--session-id") ?? argAfter("--resume") ?? "S-C4";
const mcpPath = argAfter("--mcp-config");
let socketPath = null;
if (mcpPath) {
  try {
    const parsed = JSON.parse(readFileSync(mcpPath, "utf8"));
    socketPath = parsed?.mcpServers?.ogb?.args?.[1] ?? null;
  } catch {}
}
const out = (o) => process.stdout.write(JSON.stringify(o) + "\n");
let n = 0;

function askBroker(req) {
  return new Promise((resolve, reject) => {
    const conn = net.createConnection(socketPath);
    let buf = "";
    conn.on("connect", () => {
      conn.write(JSON.stringify({ t: "ask", ...req }) + "\n");
    });
    conn.on("data", (chunk) => {
      buf += chunk.toString("utf8");
      const nl = buf.indexOf("\n");
      if (nl !== -1) {
        const line = buf.slice(0, nl);
        conn.end();
        resolve(JSON.parse(line));
      }
    });
    conn.on("error", reject);
  });
}

const rl = createInterface({ input: process.stdin });
rl.on("line", async (line) => {
  if (!line.trim()) return;
  n += 1;
  const msg = JSON.parse(line);
  const content = String(msg?.message?.content ?? "");
  appendFileSync(
    process.env.C4_LAUNCH_LOG,
    JSON.stringify({
      pid: process.pid,
      argv: args,
      permissionMode: argAfter("--permission-mode"),
      permissionPromptTool: argAfter("--permission-prompt-tool"),
      socketPath,
    }) + "\n",
  );
  out({
    type: "system",
    subtype: "init",
    session_id: sessionId,
    model: "claude-sonnet-5",
    permissionMode: argAfter("--permission-mode"),
  });
  let replyText = `ok-turn-${n}`;
  const marker = "ASK_PERM:";
  const idx = content.indexOf(marker);
  if (idx !== -1) {
    const raw = content.slice(idx + marker.length).trim().split("\n")[0];
    const req = JSON.parse(raw);
    const ans = await askBroker(req);
    replyText = `BROKER_ANSWER:${JSON.stringify(ans)}`;
  }
  const usage = { input_tokens: 10, cache_read_input_tokens: 2, output_tokens: 5 };
  out({ type: "assistant", message: { content: [{ type: "text", text: replyText }], usage } });
  out({ type: "result", is_error: false, stop_reason: "end_turn", total_cost_usd: 0.01 * n, usage });
});
"#,
    )
    .unwrap();

    std::fs::write(
        dir.join("config.json"),
        serde_json::to_string(&json!({
            "instances": {
                "claude": {
                    "driver": "claudeAgent",
                    "config": { "cli": cli.to_string_lossy() }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let mut env: HashMap<String, String> = std::env::vars().collect();
    env.insert("TZ".to_owned(), "UTC".to_owned());
    env.insert(
        "C4_LAUNCH_LOG".to_owned(),
        launch_log.to_string_lossy().into_owned(),
    );
    let app = App::open_with_port(
        Settings::load(&dir, &env).unwrap(),
        0,
        None,
        Some((
            std::path::PathBuf::from("/fake/launch-isolated-server"),
            "omb-permission-proxy".to_owned(),
        )),
    )
    .unwrap();

    // Create a bot in "ask" mode (below Full access).
    let (create_st, made) = call(
        &app,
        "POST",
        "/api/bots",
        r#"{"name":"C4 Bot","settings":{"approvalMode":"ask"}}"#,
    )
    .await;
    assert_eq!(create_st, 201);
    assert_eq!(made["bot"]["approvalMode"], json!("ask"));
    let bot_id = made["bot"]["id"].as_str().unwrap().to_owned();
    let thread_id = made["bot"]["threadId"].as_str().unwrap().to_owned();

    let wait_idle = |app: Arc<App>, bot_id: String, thread_id: String| async move {
        for _ in 0..300 {
            let (_, resp) = call(&app, "GET", &format!("/api/bots/{bot_id}"), "").await;
            let idle = resp["bot"]["tasks"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|t| t["threadId"] == thread_id)
                .is_some_and(|t| t["busy"] == json!(false));
            if idle {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("thread did not return to idle");
    };

    let read_launches = || -> Vec<Value> {
        std::fs::read_to_string(&launch_log)
            .unwrap()
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect()
    };

    // 1. Test all 4 approval modes (`ask`, `ask` warm reuse, `edits`, `auto`, `full`) and argv/contract switch.
    for (i, text) in ["turn 1 ask", "turn 2 ask warm"].iter().enumerate() {
        let (st, body) = call(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/messages"),
            &json!({ "text": text, "threadId": thread_id }).to_string(),
        )
        .await;
        assert_eq!(st, 202, "turn {} in ask mode failed: {body}", i + 1);
        wait_idle(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;
    }

    for (mode, expected_flag) in [
        ("edits", "acceptEdits"),
        ("auto", "auto"),
        ("full", "bypassPermissions"),
    ] {
        let patch_body = if mode == "full" {
            json!({ "approvalMode": mode, "confirmFullAccess": true })
        } else {
            json!({ "approvalMode": mode })
        };
        let (pst, pbody) = call(
            &app,
            "PATCH",
            &format!("/api/bots/{bot_id}"),
            &patch_body.to_string(),
        )
        .await;
        assert_eq!(pst, 200, "patch to {mode} failed: {pbody}");
        let (st, body) = call(
            &app,
            "POST",
            &format!("/api/bots/{bot_id}/messages"),
            &json!({ "text": format!("turn in {mode}"), "threadId": thread_id }).to_string(),
        )
        .await;
        assert_eq!(st, 202, "turn in {mode} failed: {body}");
        wait_idle(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;

        let launches = read_launches();
        let last = launches.last().unwrap();
        assert_eq!(last["permissionMode"], json!(expected_flag));
        if mode == "full" {
            assert_eq!(last["permissionPromptTool"], Value::Null);
        } else {
            assert_eq!(last["permissionPromptTool"], json!("mcp__ogb__approve"));
            let argv: Vec<&str> = last["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            let model_idx = argv.iter().position(|a| *a == "--model").unwrap();
            let ppt_idx = argv
                .iter()
                .position(|a| *a == "--permission-prompt-tool")
                .unwrap();
            let mcp_idx = argv.iter().position(|a| *a == "--mcp-config").unwrap();
            assert!(
                model_idx < ppt_idx && ppt_idx < mcp_idx,
                "flag ordering mismatch: {argv:?}"
            );
        }
    }

    let launches = read_launches();
    assert_eq!(launches.len(), 5);
    assert_eq!(launches[0]["permissionMode"], json!("default"));
    assert_eq!(
        launches[0]["permissionPromptTool"],
        json!("mcp__ogb__approve")
    );
    // Warm reuse within the same mode ("ask" -> "ask").
    assert_eq!(launches[0]["pid"], launches[1]["pid"]);
    // Switching approval mode changes the warm contract key and restarts the CLI process.
    assert_ne!(launches[1]["pid"], launches[2]["pid"]);
    assert_ne!(launches[2]["pid"], launches[3]["pid"]);
    assert_ne!(launches[3]["pid"], launches[4]["pid"]);

    // 2. Switch back to "ask" and exercise live permission requests -> /respond round-trips.
    let (pst, _) = call(
        &app,
        "PATCH",
        &format!("/api/bots/{bot_id}"),
        r#"{"approvalMode":"ask"}"#,
    )
    .await;
    assert_eq!(pst, 200);

    let wait_card = |app: Arc<App>, bot_id: String, _thread_id: String, req_id: String| async move {
        for _ in 0..300 {
            let (gst, resp) = call(&app, "GET", &format!("/api/bots/{bot_id}"), "").await;
            assert_eq!(gst, 200);
            if let Some(msg) = resp["bot"]["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|m| m["card"]["requestId"] == req_id)
                .cloned()
            {
                return msg;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("permission card {req_id} never appeared");
    };

    let last_bot_reply = |app: Arc<App>, bot_id: String, _thread_id: String| async move {
        let (gst, resp) = call(&app, "GET", &format!("/api/bots/{bot_id}"), "").await;
        assert_eq!(gst, 200);
        resp["bot"]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "bot" && m["kind"] == "text")
            .unwrap()["text"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    // 2a. Allow with `always: true` via POST /api/bots/{id}/respond.
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/messages"),
        &json!({
            "text": r#"ASK_PERM:{"id":"perm-allow","tool":"Bash","input":{"command":"echo allow-once"}}"#,
            "threadId": thread_id,
        })
        .to_string(),
    )
    .await;
    assert_eq!(st, 202);
    let card_msg = wait_card(
        Arc::clone(&app),
        bot_id.clone(),
        thread_id.clone(),
        "perm-allow".to_owned(),
    )
    .await;
    assert_eq!(card_msg["card"]["title"], json!("Approval needed"));
    assert_eq!(card_msg["card"]["requestType"], json!("permission"));
    assert_eq!(card_msg["card"]["tool"], json!("Bash"));
    assert_eq!(card_msg["card"]["allowSession"], json!(true));
    assert_eq!(
        card_msg["card"]["commandAllowlist"]["command"],
        json!("echo allow-once")
    );
    let (_, bot_waiting) = call(&app, "GET", &format!("/api/bots/{bot_id}"), "").await;
    assert_eq!(bot_waiting["bot"]["activity"], json!("waiting-on-you"));

    let (rst, rbody) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/respond"),
        &json!({
            "threadId": thread_id,
            "requestId": "perm-allow",
            "behavior": "allow",
            "always": true,
        })
        .to_string(),
    )
    .await;
    assert_eq!(
        (rst, rbody),
        (200, json!({ "ok": true, "outcome": "allowed-session" }))
    );
    wait_idle(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;
    let reply_a = last_bot_reply(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;
    let ans_a: Value =
        serde_json::from_str(reply_a.strip_prefix("BROKER_ANSWER:").unwrap()).unwrap();
    assert_eq!(ans_a["behavior"], json!("allow"));
    assert_eq!(ans_a["always"], json!(true));
    assert_eq!(ans_a["source"], json!("user"));

    // 2b. Deny via POST /api/threads/{id}/respond.
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/messages"),
        &json!({
            "text": r#"ASK_PERM:{"id":"perm-deny","tool":"Bash","input":{"command":"rm -rf /tmp/x"}}"#,
            "threadId": thread_id,
        })
        .to_string(),
    )
    .await;
    assert_eq!(st, 202);
    let _ = wait_card(
        Arc::clone(&app),
        bot_id.clone(),
        thread_id.clone(),
        "perm-deny".to_owned(),
    )
    .await;
    let (rst, rbody) = call(
        &app,
        "POST",
        &format!("/api/threads/{thread_id}/respond"),
        r#"{"requestId":"perm-deny","behavior":"deny","message":"Not now"}"#,
    )
    .await;
    assert_eq!(
        (rst, rbody),
        (200, json!({ "ok": true, "outcome": "denied" }))
    );
    wait_idle(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;
    let reply_b = last_bot_reply(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;
    let ans_b: Value =
        serde_json::from_str(reply_b.strip_prefix("BROKER_ANSWER:").unwrap()).unwrap();
    assert_eq!(ans_b["behavior"], json!("deny"));
    assert_eq!(ans_b["message"], json!("Not now"));
    assert_eq!(ans_b["source"], json!("user"));

    // 2c. Allow with `rememberCommand: true` saves exact command and auto-approves the next turn!
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/messages"),
        &json!({
            "text": r#"ASK_PERM:{"id":"perm-rem","tool":"Bash","input":{"command":"echo remembered"}}"#,
            "threadId": thread_id,
        })
        .to_string(),
    )
    .await;
    assert_eq!(st, 202);
    let _ = wait_card(
        Arc::clone(&app),
        bot_id.clone(),
        thread_id.clone(),
        "perm-rem".to_owned(),
    )
    .await;
    let (rst, rbody) = call(
        &app,
        "POST",
        &format!("/api/threads/{thread_id}/respond"),
        r#"{"requestId":"perm-rem","behavior":"allow","rememberCommand":true}"#,
    )
    .await;
    assert_eq!(
        (rst, rbody),
        (200, json!({ "ok": true, "outcome": "allowed-once" }))
    );
    wait_idle(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;
    let (list_st, list_rules) = call(
        &app,
        "GET",
        &format!("/api/bots/{bot_id}/command-allowlist"),
        "",
    )
    .await;
    assert_eq!(list_st, 200);
    assert_eq!(list_rules["rules"].as_array().unwrap().len(), 1);
    assert_eq!(list_rules["rules"][0]["command"], json!("echo remembered"));

    // Next identical Bash ask auto-approves WITHOUT any /respond call!
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/messages"),
        &json!({
            "text": r#"ASK_PERM:{"id":"perm-rem-2","tool":"Bash","input":{"command":"echo remembered"}}"#,
            "threadId": thread_id,
        })
        .to_string(),
    )
    .await;
    assert_eq!(st, 202);
    wait_idle(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;
    let reply_c = last_bot_reply(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;
    let ans_c: Value =
        serde_json::from_str(reply_c.strip_prefix("BROKER_ANSWER:").unwrap()).unwrap();
    assert_eq!(ans_c["behavior"], json!("allow"));

    // 2d. Saved `alwaysAllow` MCP tool key auto-approves WITHOUT a card.
    let data_cfg = crate::approvals::provider_tool_config("data", &crate::js::Obj::new());
    let allow_key =
        crate::approvals::provider_tool_allow_key("claude", "mcp__data__query", data_cfg.as_ref())
            .unwrap();
    let (pst, _) = call(
        &app,
        "PATCH",
        &format!("/api/bots/{bot_id}"),
        &json!({ "alwaysAllow": [allow_key] }).to_string(),
    )
    .await;
    assert_eq!(pst, 200);
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/messages"),
        &json!({
            "text": r#"ASK_PERM:{"id":"perm-mcp","tool":"mcp__data__query","input":{"sql":"SELECT 1"}}"#,
            "threadId": thread_id,
        })
        .to_string(),
    )
    .await;
    assert_eq!(st, 202);
    wait_idle(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;
    let reply_d = last_bot_reply(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;
    let ans_d: Value =
        serde_json::from_str(reply_d.strip_prefix("BROKER_ANSWER:").unwrap()).unwrap();
    assert_eq!(ans_d["behavior"], json!("allow"));

    // 2e. Bot reading its own MEMORY.md auto-approves (`own-files`).
    let mem_path = dir.join("workspaces").join(&bot_id).join("MEMORY.md");
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/messages"),
        &json!({
            "text": format!(
                "ASK_PERM:{}",
                json!({"id": "perm-own", "tool": "Read", "input": {"file_path": mem_path.to_string_lossy()}})
            ),
            "threadId": thread_id,
        })
        .to_string(),
    )
    .await;
    assert_eq!(st, 202);
    wait_idle(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;
    let reply_e = last_bot_reply(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;
    let ans_e: Value =
        serde_json::from_str(reply_e.strip_prefix("BROKER_ANSWER:").unwrap()).unwrap();
    assert_eq!(ans_e["behavior"], json!("allow"));

    // 2f. Outbound tool (`mcp__email__send_email`) shows card with `heldCode: "approval.held.outbound"`.
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/bots/{bot_id}/messages"),
        &json!({
            "text": r#"ASK_PERM:{"id":"perm-out","tool":"mcp__email__send_email","input":{"to":"a@b.com"}}"#,
            "threadId": thread_id,
        })
        .to_string(),
    )
    .await;
    assert_eq!(st, 202);
    let out_card = wait_card(
        Arc::clone(&app),
        bot_id.clone(),
        thread_id.clone(),
        "perm-out".to_owned(),
    )
    .await;
    assert_eq!(
        out_card["card"]["heldCode"],
        json!("approval.held.outbound")
    );
    let (rst, _) = call(
        &app,
        "POST",
        &format!("/api/threads/{thread_id}/respond"),
        r#"{"requestId":"perm-out","behavior":"deny"}"#,
    )
    .await;
    assert_eq!(rst, 200);
    wait_idle(Arc::clone(&app), bot_id.clone(), thread_id.clone()).await;

    // 3. Verify decisions NDJSON recorded card-shown, user-approved, user-denied, and auto-approved rows.
    let dec_dir = dir.join("decisions");
    let dec_file = std::fs::read_dir(&dec_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let rows: Vec<Value> = std::fs::read_to_string(&dec_file)
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect();
    let has_row = |req_id: &str, decision: &str, source: &str| {
        rows.iter()
            .any(|r| r["requestId"] == req_id && r["decision"] == decision && r["source"] == source)
    };
    assert!(has_row("perm-allow", "card-shown", "no-grant"));
    assert!(has_row("perm-allow", "user-approved", "user"));
    assert!(has_row("perm-deny", "user-denied", "user"));
    assert!(has_row("perm-rem-2", "auto-approved", "command-allowlist"));
    assert!(has_row("perm-mcp", "auto-approved", "tool-allowlist"));
    assert!(has_row("perm-own", "auto-approved", "own-files"));
    assert!(has_row("perm-out", "card-shown", "outbound-guard"));

    app.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn c1_c2_steering_queueing_typed_stop_and_paused_enforcement() {
    use std::collections::HashMap;
    use std::time::Duration;

    let dir = std::env::temp_dir().join(format!("orb-c12-e2e-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let gate = dir.join("turn.gate");
    let script = dir.join("fake-claude-cli.ts");
    // Fixture CLI whose turns emit an activity tool chip, pause until `TEST_GATE` exists (for
    // prompts containing "HOLD"), record any mid-turn steered stdin messages (with `uuid`), and
    // echo prompt + steered inputs in its assistant reply.
    std::fs::write(
        &script,
        r#"
const fs = require("node:fs");
const readline = require("node:readline");
if (process.argv.includes("--version")) { console.log("2.1.232 (Claude Code)"); process.exit(0); }
if (process.argv.includes("--help")) { console.log("Usage: claude\n  --autocompact <n>"); process.exit(0); }
const gate = process.env.TEST_GATE;
let turnN = 0;
let running = false;
let steered = [];
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  const content = String(msg?.message?.content ?? "");
  if (running) {
    steered.push({ text: content, hasUuid: typeof msg.uuid === "string" && msg.uuid.length > 0 });
    return;
  }
  running = true;
  turnN += 1;
  const tid = `tu-${process.pid}-${turnN}`;
  console.log(JSON.stringify({ type: "system", subtype: "init", session_id: "S-C12", model: "claude-sonnet-5" }));
  console.log(JSON.stringify({ type: "assistant", message: { content: [{ type: "tool_use", id: tid, name: "Bash", input: { command: "echo work" } }] } }));
  console.log(JSON.stringify({ type: "user", message: { content: [{ type: "tool_result", tool_use_id: tid, is_error: false, content: "ok" }] } }));
  const stripped = content
    .replace(/<system-reminder>[\s\S]*?<\/system-reminder>\s*/g, "")
    .replace(/^Current time when this message was sent:[^\n]*\n*/i, "")
    .trim();
  const lastLine = stripped.split("\n").filter((l) => l.trim()).pop() || stripped;
  const finish = () => {
    const clean = lastLine || content;
    const tail = steered.length ? ` | steered:${steered.map((s) => `${s.text}(${s.hasUuid})`).join(",")}` : "";
    console.log(JSON.stringify({ type: "assistant", message: { content: [{ type: "text", text: `reply:${clean}${tail}` }] } }));
    console.log(JSON.stringify({ type: "result", is_error: false, stop_reason: "end_turn", total_cost_usd: 0.01 * turnN }));
    running = false;
    steered = [];
  };
  if (lastLine.includes("HOLD") && !fs.existsSync(gate)) {
    const poll = setInterval(() => {
      if (!fs.existsSync(gate)) return;
      clearInterval(poll);
      setImmediate(finish);
    }, 15);
  } else {
    finish();
  }
});
"#,
    )
    .unwrap();

    let cfg = json!({
        "instances": {
            "claude": {
                "driver": "claudeAgent",
                "config": { "cli": script.to_string_lossy().as_ref() }
            }
        }
    });
    std::fs::write(dir.join("config.json"), cfg.to_string()).unwrap();

    let mut env: HashMap<String, String> = std::env::vars().collect();
    env.insert("TZ".to_owned(), "UTC".to_owned());
    env.insert("OMB_HOOKS".to_owned(), "0".to_owned());
    env.insert("TEST_GATE".to_owned(), gate.to_string_lossy().into_owned());
    let settings = crate::config::Settings::load(&dir, &env).unwrap();
    let app = App::open(settings).unwrap();

    let call = |method: &'static str, path: String, body: Value| {
        let app = Arc::clone(&app);
        async move {
            let bytes = if body.is_null() {
                Vec::new()
            } else {
                body.to_string().into_bytes()
            };
            let (path_only, query_only) = path.split_once('?').unwrap_or((path.as_str(), ""));
            let req = Incoming {
                method,
                path: path_only,
                query: query_only,
                last_event_id: None,
                viewer: crate::visibility::Viewer::All,
                is_admin: true,
                is_paired_session: false,
                companion: false,
                actor_key: None,
                sender: None,
                session_id: None,
                session_live: None,
                authorization: None,
                content_type: Some("application/json".to_owned()),
                content_length: Some(bytes.len().to_string()),
                range: None,
                computer_secret: None,
                if_none_match: None,
                companion_device: None,
                has_origin: false,
                is_same_origin: true,
                is_service: false,
                companion_device_header: None,
                body: &bytes,
                body_too_large: false,
            };
            match app.handle(req).await {
                Answer::Json(status, raw) => (status, serde_json::from_str::<Value>(&raw).unwrap()),
                Answer::NotPorted(reason) => {
                    panic!("unexpected NotPorted for {method} {path}: {reason}")
                }
                _ => panic!("unexpected non-JSON answer for {method} {path}"),
            }
        }
    };

    let wait_until = |desc: &'static str, pred: Box<dyn Fn() -> bool>| {
        let app_dbg = Arc::clone(&app);
        async move {
            for _ in 0..300 {
                if pred() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let mut store = app_dbg.store();
            let tids: Vec<(String, Option<Value>)> = store
                .bots
                .iter()
                .flat_map(|b| {
                    b.get("tasks")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|t| {
                            t.get("threadId")
                                .and_then(Value::as_str)
                                .map(|tid| (tid.to_owned(), t.get("busy").cloned()))
                        })
                })
                .collect();
            let mut dump = String::new();
            for (tid, busy) in tids {
                let msgs = store
                    .messages_for(&tid)
                    .map(|v| v.to_vec())
                    .unwrap_or_default();
                dump.push_str(&format!(
                    "\nthread {tid} busy={busy:?} queued={} msgs={:?}",
                    app_dbg.queued_count(&tid),
                    msgs.iter()
                        .map(|m| (
                            get_str(m, "role"),
                            get_str(m, "kind"),
                            get_str(m, "text"),
                            m.get("tool")
                        ))
                        .collect::<Vec<_>>()
                ));
            }
            panic!("timed out waiting for: {desc}{dump}");
        }
    };

    // Create bot Ada in department Sales.
    let (st, created) = call("POST", "/api/bots".to_owned(), json!({ "name": "Ada" })).await;
    assert_eq!(st, 201);
    let bot_id = created["bot"]["id"].as_str().unwrap().to_owned();
    let thread_id = created["bot"]["threadId"].as_str().unwrap().to_owned();
    let (st, _) = call(
        "POST",
        "/api/sidebar-sections".to_owned(),
        json!({ "name": "Sales", "botIds": [&bot_id] }),
    )
    .await;
    assert_eq!(st, 200);

    // 0) Validation: invalid followUp -> 400; followUp + widgetAction -> 400.
    let (st, body) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "hi", "followUp": "later" }),
    )
    .await;
    assert_eq!(st, 400);
    assert_eq!(body["error"], "followUp must be steer, queue or restart");
    let (st, body) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "hi", "followUp": "queue", "widgetAction": { "messageId": "m", "action": "a" } }),
    )
    .await;
    assert_eq!(st, 400);
    assert_eq!(
        body["error"],
        "only a typed message can choose how it meets the running turn"
    );

    // 1) Live steering into a busy thread (`steered: true`, `askedAt` updated, folded into reply).
    let (st, _) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "HOLD turn one" }),
    )
    .await;
    assert_eq!(st, 202);
    {
        let app_c = Arc::clone(&app);
        let tid = thread_id.clone();
        wait_until(
            "turn one activity chip",
            Box::new(move || {
                app_c
                    .store()
                    .messages_for(&tid)
                    .unwrap()
                    .iter()
                    .any(|m| get_str(m, "kind") == Some("activity"))
            }),
        )
        .await;
    }
    let steer_send_id = "steer_send_id_0123456789";
    let (st, steered) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "and also fold this", "sendId": steer_send_id }),
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(steered["ok"], true);
    assert_eq!(steered["steered"], true);
    assert_eq!(steered["threadId"], thread_id);
    assert_eq!(steered["message"]["steered"], true);
    // Non-stop message starting with "stop" on a busy thread is also steered (never treated as stop).
    let (st, non_stop) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "stop using tabs" }),
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(non_stop["steered"], true);
    // Retrying same sendId returns idempotent steered receipt.
    let (st, steered_retry) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "and also fold this", "sendId": steer_send_id }),
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(steered_retry["steered"], true);
    assert_eq!(steered_retry["message"]["id"], steered["message"]["id"]);

    tokio::time::sleep(Duration::from_millis(40)).await;
    std::fs::write(&gate, "go").unwrap();
    {
        let app_c = Arc::clone(&app);
        let bid = bot_id.clone();
        let tid = thread_id.clone();
        wait_until(
            "turn one settle",
            Box::new(move || !app_c.store().thread_busy(&bid, &tid)),
        )
        .await;
    }
    {
        let mut store = app.store();
        let msgs = store.messages_for(&thread_id).unwrap();
        let reply = msgs
            .iter()
            .rev()
            .find(|m| get_str(m, "role") == Some("bot") && get_str(m, "kind") == Some("text"))
            .and_then(|m| get_str(m, "text"))
            .unwrap();
        assert!(
            reply.contains("steered:and also fold this(true),stop using tabs(true)"),
            "expected steered lines folded into reply, got: {reply}"
        );
    }

    // 2) Queueing (`followUp: "queue"`), `DELETE /queue/{id}`, `POST /queue/{id}/steer`, and auto-drain.
    let _ = std::fs::remove_file(&gate);
    let (st, _) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "HOLD turn two" }),
    )
    .await;
    assert_eq!(st, 202);
    {
        let app_c = Arc::clone(&app);
        let tid = thread_id.clone();
        wait_until(
            "turn two active",
            Box::new(move || {
                app_c
                    .store()
                    .messages_for(&tid)
                    .unwrap()
                    .iter()
                    .filter(|m| get_str(m, "kind") == Some("activity"))
                    .count()
                    >= 2
            }),
        )
        .await;
    }

    // Empty queue -> DELETE and steer return 404.
    let (st, err) = call(
        "DELETE",
        format!("/api/bots/{bot_id}/queue/missing-qid"),
        json!({ "threadId": &thread_id }),
    )
    .await;
    assert_eq!(st, 404);
    assert_eq!(err["error"], "no such queued message");
    let (st, err) = call(
        "POST",
        format!("/api/bots/{bot_id}/queue/missing-qid/steer"),
        json!({ "threadId": &thread_id }),
    )
    .await;
    assert_eq!(st, 404);
    assert_eq!(err["error"], "no such queued message");

    // Enqueue Q1 (to be cancelled) and Q2 (to be promoted via /steer).
    let q1_send_id = "queued_cancel_id_01234567";
    let (st, q1) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "cancel me", "followUp": "queue", "sendId": q1_send_id }),
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(q1["ok"], true);
    assert_eq!(q1["queued"], true);
    let q1_id = q1["queueId"].as_str().unwrap().to_owned();

    // Idempotent retry of queued sendId returns same queueId; conflicting text returns 409.
    let (st, q1_dup) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "cancel me", "followUp": "queue", "sendId": q1_send_id }),
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(q1_dup["queueId"], q1_id);
    let (st, _) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "different text", "followUp": "queue", "sendId": q1_send_id }),
    )
    .await;
    assert_eq!(st, 409);

    let (st, q2) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "promote via steer", "followUp": "queue" }),
    )
    .await;
    assert_eq!(st, 202);
    let q2_id = q2["queueId"].as_str().unwrap().to_owned();

    // `GET /api/bots` exposes both queued chips in `botQueuedMessages`.
    let (st, listed) = call("GET", "/api/bots".to_owned(), Value::Null).await;
    assert_eq!(st, 200);
    assert_eq!(
        listed["botQueuedMessages"][&thread_id]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Cancel Q1 via DELETE -> 200 `{ok:true}`, retrying cancelled sendId -> 409.
    let (st, del_res) = call(
        "DELETE",
        format!("/api/bots/{bot_id}/queue/{q1_id}"),
        json!({ "threadId": &thread_id }),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(del_res, json!({ "ok": true }));
    let (st, _) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "cancel me", "followUp": "queue", "sendId": q1_send_id }),
    )
    .await;
    assert_eq!(st, 409);

    // Promote Q2 to live steer via POST .../queue/{queueId}/steer -> 200 `{ok:true, steered:true, ...}`.
    let (st, promoted) = call(
        "POST",
        format!("/api/bots/{bot_id}/queue/{q2_id}/steer"),
        json!({ "threadId": &thread_id }),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(promoted["ok"], true);
    assert_eq!(promoted["steered"], true);
    assert_eq!(promoted["queueIds"], json!([q2_id]));
    assert_eq!(promoted["messages"][0]["steered"], true);
    assert_eq!(promoted["messages"][0]["queueId"], q2_id);

    // Queue Q3 to auto-drain after turn two completes!
    let (st, q3) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "auto drained task", "followUp": "queue" }),
    )
    .await;
    assert_eq!(st, 202);
    let q3_id = q3["queueId"].as_str().unwrap().to_owned();

    // Release gate: turn two finishes with promoted Q2 steered, then Q3 drains and finishes!
    tokio::time::sleep(Duration::from_millis(40)).await;
    std::fs::write(&gate, "go").unwrap();
    {
        let app_c = Arc::clone(&app);
        let bid = bot_id.clone();
        let tid = thread_id.clone();
        wait_until(
            "auto-drained turn three reply and settle",
            Box::new(move || {
                let mut s = app_c.store();
                !s.thread_busy(&bid, &tid)
                    && s.messages_for(&tid).unwrap().iter().any(|m| {
                        get_str(m, "role") == Some("bot")
                            && get_str(m, "kind") == Some("text")
                            && get_str(m, "text")
                                .is_some_and(|t| t.contains("reply:auto drained task"))
                    })
            }),
        )
        .await;
    }
    {
        let mut store = app.store();
        let msgs = store.messages_for(&thread_id).unwrap();
        assert!(
            msgs.iter()
                .any(|m| get_str(m, "queueId") == Some(q3_id.as_str())
                    && get_str(m, "text") == Some("auto drained task"))
        );
        assert!(msgs.iter().any(|m| get_str(m, "role") == Some("bot")
            && get_str(m, "text").is_some_and(|t| t.contains("steered:promote via steer(true)"))));
    }

    // 3) `followUp: "restart"` stops a busy turn and runs as the next turn.
    let _ = std::fs::remove_file(&gate);
    let (st, _) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "HOLD turn to restart" }),
    )
    .await;
    assert_eq!(st, 202);
    {
        let app_c = Arc::clone(&app);
        let tid = thread_id.clone();
        wait_until(
            "restart target active",
            Box::new(move || {
                app_c
                    .store()
                    .messages_for(&tid)
                    .unwrap()
                    .iter()
                    .rev()
                    .take_while(|m| get_str(m, "role") != Some("user"))
                    .any(|m| get_str(m, "kind") == Some("activity"))
            }),
        )
        .await;
    }
    let (st, restarted) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "fresh restarted prompt", "followUp": "restart" }),
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(restarted["queued"], true);
    {
        let app_c = Arc::clone(&app);
        let bid = bot_id.clone();
        let tid = thread_id.clone();
        wait_until(
            "restarted turn completes",
            Box::new(move || {
                let mut s = app_c.store();
                !s.thread_busy(&bid, &tid)
                    && s.messages_for(&tid).unwrap().iter().any(|m| {
                        get_str(m, "role") == Some("bot")
                            && get_str(m, "text")
                                .is_some_and(|t| t.contains("reply:fresh restarted prompt"))
                    })
            }),
        )
        .await;
    }

    // 4) Typed stop commands: plain `stop` on busy thread, `@everyone stop` across bot threads,
    //    `@everyone alles stoppen` when idle, and non-stop `@everyone hello` runs normally!
    let _ = std::fs::remove_file(&gate);
    let (st, _) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "HOLD to be typed-stopped" }),
    )
    .await;
    assert_eq!(st, 202);
    {
        let app_c = Arc::clone(&app);
        let tid = thread_id.clone();
        wait_until(
            "busy before plain stop",
            Box::new(move || {
                app_c
                    .store()
                    .messages_for(&tid)
                    .unwrap()
                    .iter()
                    .rev()
                    .take_while(|m| get_str(m, "role") != Some("user"))
                    .any(|m| get_str(m, "kind") == Some("activity"))
            }),
        )
        .await;
    }
    let (st, stop_res) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "Stop now!" }),
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(stop_res["ok"], true);
    assert!(stop_res.get("queued").is_none());
    assert!(stop_res.get("steered").is_none());
    {
        let app_c = Arc::clone(&app);
        let bid = bot_id.clone();
        let tid = thread_id.clone();
        wait_until(
            "plain stop settles",
            Box::new(move || !app_c.store().thread_busy(&bid, &tid)),
        )
        .await;
    }

    // Side thread busy -> `@everyone stop` on main thread stops the side thread!
    let (st, side) = call(
        "POST",
        format!("/api/bots/{bot_id}/tasks"),
        json!({ "title": "Side", "select": false }),
    )
    .await;
    assert_eq!(st, 201);
    let side_tid = side["task"]["threadId"].as_str().unwrap().to_owned();
    let (st, _) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "HOLD side work", "threadId": &side_tid }),
    )
    .await;
    assert_eq!(st, 202);
    {
        let app_c = Arc::clone(&app);
        let bid = bot_id.clone();
        let tid = side_tid.clone();
        wait_until(
            "side thread busy",
            Box::new(move || app_c.store().thread_busy(&bid, &tid)),
        )
        .await;
    }
    let (st, ev_stop) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "@everyone stop", "threadId": &thread_id }),
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(ev_stop["ok"], true);
    {
        let app_c = Arc::clone(&app);
        let bid = bot_id.clone();
        let tid = side_tid.clone();
        wait_until(
            "side thread stopped by @everyone stop",
            Box::new(move || !app_c.store().thread_busy(&bid, &tid)),
        )
        .await;
    }

    // Idle `@everyone alles stoppen` starts NO engine and appends the nothingRunning activity row.
    let (st, idle_stop) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "@everyone alles stoppen", "threadId": &thread_id }),
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(idle_stop["ok"], true);
    assert!(!app.store().thread_busy(&bot_id, &thread_id));
    {
        let mut store = app.store();
        let last = store.messages_for(&thread_id).unwrap().last().unwrap();
        assert_eq!(last["tool"]["name"], crate::stop_line::STOP_NOTHING_RUNNING);
    }

    // Non-stop `@everyone hello` runs normally (NOT 501)!
    std::fs::write(&gate, "go").unwrap();
    let (st, hello_res) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "@everyone hello", "threadId": &thread_id }),
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(hello_res["ok"], true);
    {
        let app_c = Arc::clone(&app);
        let bid = bot_id.clone();
        let tid = thread_id.clone();
        wait_until(
            "@everyone hello reply",
            Box::new(move || {
                let mut s = app_c.store();
                !s.thread_busy(&bid, &tid)
                    && s.messages_for(&tid).unwrap().iter().any(|m| {
                        get_str(m, "role") == Some("bot")
                            && get_str(m, "text")
                                .is_some_and(|t| t.contains("reply:@everyone hello"))
                    })
            }),
        )
        .await;
    }

    // 5) Paused enforcement (`POST /api/paused` -> 409 `code: "bot_held"` for bot, department, all).
    let before_count = app.store().messages_for(&thread_id).unwrap().len();
    let (st, paused_bot) = call(
        "POST",
        "/api/paused".to_owned(),
        json!({ "kind": "bot", "id": &bot_id, "paused": true }),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(paused_bot["heldBots"], json!([&bot_id]));

    let (st, refused) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "should be refused", "threadId": &thread_id }),
    )
    .await;
    assert_eq!(st, 409);
    assert_eq!(refused["code"], "bot_held");
    assert!(
        refused["error"].as_str().unwrap().contains("Ada is paused"),
        "unexpected error: {refused}"
    );
    // Refusal must NOT append any user message!
    assert_eq!(
        app.store().messages_for(&thread_id).unwrap().len(),
        before_count
    );

    // Unpause bot -> pause department -> still refused with department message!
    let (st, _) = call(
        "POST",
        "/api/paused".to_owned(),
        json!({ "kind": "bot", "id": &bot_id, "paused": false }),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = call(
        "POST",
        "/api/paused".to_owned(),
        json!({ "kind": "department", "id": "Sales", "paused": true }),
    )
    .await;
    assert_eq!(st, 200);
    let (st, refused_dept) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "dept paused", "threadId": &thread_id }),
    )
    .await;
    assert_eq!(st, 409);
    assert_eq!(refused_dept["code"], "bot_held");
    assert!(
        refused_dept["error"]
            .as_str()
            .unwrap()
            .contains("Sales department")
    );
    // Renaming a paused department keeps its hold under the new name!
    let (st, _) = call(
        "PATCH",
        "/api/sidebar-sections?section=Sales".to_owned(),
        json!({ "name": "Revenue" }),
    )
    .await;
    assert_eq!(st, 200);
    let (st, refused_renamed) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "renamed dept paused", "threadId": &thread_id }),
    )
    .await;
    assert_eq!(st, 409);
    assert_eq!(refused_renamed["code"], "bot_held");
    assert!(
        refused_renamed["error"]
            .as_str()
            .unwrap()
            .contains("Revenue department")
    );
    // Unpause renamed department, pause all -> refused with `bot_held` ("Every bot is paused...").
    let (st, _) = call(
        "POST",
        "/api/paused".to_owned(),
        json!({ "kind": "department", "id": "Revenue", "paused": false }),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = call(
        "POST",
        "/api/paused".to_owned(),
        json!({ "kind": "all", "paused": true }),
    )
    .await;
    assert_eq!(st, 200);
    let (st, refused_all) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "all paused", "threadId": &thread_id }),
    )
    .await;
    assert_eq!(st, 409);
    assert_eq!(refused_all["code"], "bot_held");
    assert!(
        refused_all["error"]
            .as_str()
            .unwrap()
            .contains("Every bot is paused")
    );
    // Unpause all -> message succeeds again!
    let (st, _) = call(
        "POST",
        "/api/paused".to_owned(),
        json!({ "kind": "all", "paused": false }),
    )
    .await;
    assert_eq!(st, 200);
    let (st, resumed_ok) = call(
        "POST",
        format!("/api/bots/{bot_id}/messages"),
        json!({ "text": "back to work", "threadId": &thread_id }),
    )
    .await;
    assert_eq!(st, 202);
    assert_eq!(resumed_ok["ok"], true);
    {
        let app_c = Arc::clone(&app);
        let bid = bot_id.clone();
        let tid = thread_id.clone();
        wait_until(
            "resumed turn completes",
            Box::new(move || {
                let mut s = app_c.store();
                !s.thread_busy(&bid, &tid)
                    && s.messages_for(&tid).unwrap().iter().any(|m| {
                        get_str(m, "role") == Some("bot")
                            && get_str(m, "text").is_some_and(|t| t.contains("reply:back to work"))
                    })
            }),
        )
        .await;
    }

    app.sessions.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}
