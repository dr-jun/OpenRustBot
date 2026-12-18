//! Against a data directory the original wrote.
//!
//! `tests/fixtures/original-slice2/` is the `bots.json` and `messages.db` OpenMausBot v0.1.177
//! (`f02fb41`) left after one run of the Slice 2 parity scenario (synthetic bots, the fake Claude
//! fixture, a temporary home). These tests read it with this crate and compare a database created
//! here with it.

use std::path::{Path, PathBuf};

use openmausbot_storage::db::MessageDb;
use openmausbot_storage::history::History;
use openmausbot_storage::message::Message;
use openmausbot_storage::registry::Registry;
use openmausbot_storage::search::search_for_owner;
use rusqlite::types::Value as SqlValue;

const LITERAL: &str = "OmbStorageProbe 🚇 서울역 東京都 ÉCOLE 10%_\\ fee";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/original-slice2")
}

/// A private copy: opening a WAL database creates files beside it.
fn copy_of_fixture(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orb-fixture-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a directory");
    for file in ["bots.json", "messages.db"] {
        std::fs::copy(fixture().join(file), dir.join(file)).expect("a copy");
    }
    dir
}

fn schema(db: &MessageDb) -> Vec<(String, String, String, Option<String>)> {
    let mut statement = db
        .connection()
        .prepare("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name")
        .expect("statement");
    statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .expect("rows")
        .collect::<Result<_, _>>()
        .expect("schema")
}

fn rows(db: &MessageDb, sql: &str) -> Vec<Vec<SqlValue>> {
    let mut statement = db.connection().prepare(sql).expect("statement");
    let columns = statement.column_count();
    statement
        .query_map([], |row| {
            (0..columns).map(|i| row.get::<_, SqlValue>(i)).collect()
        })
        .expect("rows")
        .collect::<Result<_, _>>()
        .expect("values")
}

#[test]
fn a_database_created_here_has_the_schema_the_original_creates() {
    let dir = copy_of_fixture("schema");
    let original = MessageDb::open_read_only(dir.join("messages.db")).expect("the original's file");
    let ours = MessageDb::open_in_memory().expect("ours");
    let (theirs, ours) = (schema(&original), schema(&ours));
    assert_eq!(
        theirs.len(),
        ours.len(),
        "the same number of tables, indexes, views and triggers"
    );
    for (theirs, ours) in theirs.iter().zip(&ours) {
        assert_eq!(theirs, ours);
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_originals_file_opens_as_owner_without_a_schema_change() {
    let dir = copy_of_fixture("owner");
    let before = schema(&MessageDb::open_read_only(dir.join("messages.db")).expect("reader"));
    let owner = MessageDb::open(dir.join("messages.db")).expect("owner");
    assert_eq!(schema(&owner), before);
    assert_eq!(owner.journal_mode().expect("mode"), "wal");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn every_row_written_here_equals_the_row_the_original_wrote() {
    let dir = copy_of_fixture("rows");
    let original = MessageDb::open_read_only(dir.join("messages.db")).expect("the original's file");
    let ours = MessageDb::open_in_memory().expect("ours");
    let all = "SELECT thread_id, id, at, typeof(at), role, kind, text, json, search_text FROM messages ORDER BY rowid";
    let theirs = rows(&original, all);
    assert!(theirs.len() >= 7, "the fixture has the scenario's rows");
    for row in &theirs {
        let (SqlValue::Text(thread), SqlValue::Text(json)) = (&row[0], &row[7]) else {
            panic!("a row without a thread or JSON");
        };
        let message = Message::from_stored(json.clone()).expect("a message");
        // Unchanged, a message is answered with the text the original stored.
        assert_eq!(&serde_json::to_string(&message).expect("JSON"), json);
        ours.insert_message(thread, &message).expect("insert");
    }
    assert_eq!(rows(&ours, all), theirs);

    // The active leaves carry over, and then every conversation pages the same from both files.
    for row in rows(
        &original,
        "SELECT thread_id, active_leaf_id FROM thread_state",
    ) {
        let (SqlValue::Text(thread), SqlValue::Text(leaf)) = (&row[0], &row[1]) else {
            panic!("a thread without a leaf");
        };
        ours.set_active_leaf(thread, Some(leaf)).expect("leaf");
        let (theirs, ours) = (History::new(&original, &dir), History::new(&ours, &dir));
        for limit in [0, 1, 2, 50] {
            let page = |history: &History<'_>| {
                serde_json::to_string(
                    &history
                        .tail(thread, limit)
                        .expect("read")
                        .into_wire()
                        .expect("page"),
                )
                .expect("JSON")
            };
            assert_eq!(page(&ours), page(&theirs), "{thread} limit {limit}");
        }
        assert_eq!(
            ours.active_path_ids(thread).expect("path"),
            theirs.active_path_ids(thread).expect("path")
        );
    }
    let fts =
        "SELECT rowid FROM messages_fts WHERE messages_fts MATCH '\"東 京 都\"' ORDER BY rowid";
    assert_eq!(rows(&ours, fts).len(), rows(&original, fts).len());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_scenarios_end_state_reads_as_the_original_answered_it() {
    let dir = copy_of_fixture("read");
    let db = MessageDb::open_read_only(dir.join("messages.db")).expect("the original's file");
    let registry = Registry::load(&dir).expect("bots.json");
    let history = History::new(&db, &dir);

    // S2-15: after the bulk deletion only the fork still holds the literal.
    let hits = search_for_owner(&db, &history, &registry, "서울역", 40, None)
        .expect("search")
        .expect("hits");
    assert_eq!(hits.len(), 1);
    let hit = serde_json::to_value(&hits[0]).expect("JSON");
    let probe_a = registry
        .bots()
        .iter()
        .find(|bot| bot["name"] == "Slice2 Probe A")
        .expect("Slice2 Probe A");
    assert_eq!(hit["botId"], probe_a["id"]);
    assert_eq!(hit["name"], "Slice2 Probe A");
    assert_eq!(hit["snippet"], LITERAL);
    assert_eq!(
        (hit["matchStart"].as_u64(), hit["matchLength"].as_u64()),
        (Some(19), Some(3))
    );
    assert_eq!(hit["onActivePath"], true);
    // The fork is titled from the message it was made at, and it is the thread the hit is in.
    let fork = probe_a["tasks"]
        .as_array()
        .expect("tasks")
        .iter()
        .find(|task| !task["origin"].is_null() && task.get("origin").is_some())
        .expect("the fork");
    assert_eq!(hit["threadId"], fork["threadId"]);
    assert_eq!(hit["task"], fork["title"]);
    assert_eq!(hit["messageId"], fork["origin"]["messageId"]);

    // The deleted conversation is no bot's any more.
    let deleted = fork["origin"]["threadId"]
        .as_str()
        .expect("the source thread");
    assert!(!registry.has_thread(deleted));
    assert!(
        search_for_owner(&db, &history, &registry, "서울역", 40, Some(deleted))
            .expect("search")
            .is_none()
    );

    // The fork's page: the anchor is its last message and its active leaf.
    let thread = fork["threadId"].as_str().expect("thread");
    let page = history.tail(thread, 50).expect("read");
    assert!(!page.has_more);
    assert_eq!(
        page.messages.last().and_then(|m| m.str_field("text")),
        Some(LITERAL)
    );
    assert_eq!(
        page.active_leaf_id.as_deref(),
        fork["origin"]["messageId"].as_str()
    );
    let _ = std::fs::remove_dir_all(dir);
}
