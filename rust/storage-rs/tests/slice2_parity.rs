//! Slice 2 storage behavior, case by case as `OpenMausBot-Slice2-parity_v1.0.0` (`S2-02`..`S2-18`)
//! observed it on OpenMausBot v0.1.177 (`f02fb41`). The HTTP comparison against the running original is
//! `scripts/slice2-parity.sh`; these tests hold the same expectations at the storage layer.

use openmausbot_storage::bulk_delete::bulk_delete_thread_ids;
use openmausbot_storage::cjk::{
    cjk_search_text, cjk_token_parts, fts_phrase, without_search_marks,
};
use openmausbot_storage::db::MessageDb;
use openmausbot_storage::history::History;
use openmausbot_storage::message::Message;
use openmausbot_storage::registry::Registry;
use openmausbot_storage::search::{ShownHit, search_for_owner};
use serde_json::{Value, json};

const TOKEN: &str = "OmbStorageProbe";
const LITERAL: &str = "OmbStorageProbe 🚇 서울역 東京都 ÉCOLE 10%_\\ fee";
const DECOY: &str = "OmbStorageProbe ÉCOLE 100xx fee";
const SIBLING: &str = "OmbStorageProbe second thread";

/// A message as `Store.appendMessage` builds it: `{ id, at, parentId, ...message }`.
fn message(
    id: &str,
    at: i64,
    parent: Option<&str>,
    role: &str,
    kind: &str,
    text: Option<&str>,
) -> Message {
    let mut value = json!({ "id": id, "at": at, "parentId": parent, "role": role, "kind": kind });
    if let Some(text) = text {
        value["text"] = json!(text);
    }
    Message::from_fields(value.as_object().cloned().expect("an object")).expect("a message")
}

fn record(value: Value) -> serde_json::Map<String, Value> {
    value.as_object().cloned().expect("a record")
}

/// The conversations of the parity scenario before its fork and deletions.
fn scenario(db: &MessageDb) -> Registry {
    let mut at = 1_000;
    let mut say = |thread: &str,
                   id: &str,
                   parent: Option<&str>,
                   role: &str,
                   kind: &str,
                   text: Option<&str>| {
        at += 10;
        db.append_message(thread, &message(id, at, parent, role, kind, text))
            .expect("append");
    };
    say(
        "a-main",
        "a-intro",
        None,
        "bot",
        "text",
        Some("Hi, I am Probe A."),
    );
    say(
        "a-main",
        "literal",
        Some("a-intro"),
        "user",
        "text",
        Some(LITERAL),
    );
    say(
        "a-main",
        "literal-reply",
        Some("literal"),
        "bot",
        "text",
        Some("hello from fake claude"),
    );
    say(
        "b-main",
        "b-intro",
        None,
        "bot",
        "text",
        Some("Hi, I am Probe B."),
    );
    say(
        "b-main",
        "decoy",
        Some("b-intro"),
        "user",
        "text",
        Some(DECOY),
    );
    say(
        "b-main",
        "decoy-reply",
        Some("decoy"),
        "bot",
        "text",
        Some("hello from fake claude"),
    );
    say("a-sibling", "sibling", None, "user", "text", Some(SIBLING));
    say(
        "a-sibling",
        "sibling-reply",
        Some("sibling"),
        "bot",
        "text",
        Some("hello from fake claude"),
    );
    Registry::from_lists(
        vec![
            record(
                json!({ "id": "a", "name": "Slice2 Probe A", "threadId": "a-sibling", "tasks": [
                { "threadId": "a-sibling", "title": "Slice2 Sibling" },
                { "threadId": "a-main", "title": LITERAL }] }),
            ),
            record(
                json!({ "id": "b", "name": "Slice2 Probe B", "threadId": "b-main", "tasks": [
                { "threadId": "b-main", "title": DECOY }] }),
            ),
        ],
        Vec::new(),
    )
}

fn search(
    db: &MessageDb,
    registry: &Registry,
    q: &str,
    limit: u32,
    thread: Option<&str>,
) -> Option<Vec<ShownHit>> {
    let history = History::new(db, std::env::temp_dir().join("orb-no-legacy-files"));
    search_for_owner(db, &history, registry, q, limit, thread).expect("search")
}

fn highlight(hit: &ShownHit) -> String {
    hit.hit
        .snippet
        .slice(
            hit.hit.match_start,
            hit.hit.match_start + hit.hit.match_length,
        )
        .to_string_lossy()
}

#[test]
fn s2_02_to_08_search_fields_order_scope_and_missing_thread() {
    let db = MessageDb::open_in_memory().expect("db");
    let registry = scenario(&db);

    // S2-02: a substring of a Hangul word; 🚇 counts two code units, so 울역 starts at 20.
    let hits = search(&db, &registry, "울역", 40, None).expect("hits");
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    assert_eq!(hit.hit.message_id, "literal");
    assert_eq!(hit.bot_id.as_deref(), Some("a"));
    assert_eq!(hit.hit.snippet.to_string_lossy(), LITERAL);
    assert_eq!((hit.hit.match_start, hit.hit.match_length), (20, 2));
    assert_eq!(highlight(hit), "울역");
    assert!(hit.on_active_path);

    // S2-03: Han characters in the middle of a run.
    let hits = search(&db, &registry, "京都", 40, None).expect("hits");
    assert_eq!((hits[0].hit.match_start, hits[0].hit.match_length), (24, 2));
    assert_eq!(highlight(&hits[0]), "京都");

    // S2-04: Unicode lowercase, and LIKE's wildcards and escape character taken literally.
    let hits = search(&db, &registry, "école 10%_\\", 40, None).expect("hits");
    assert_eq!(hits.len(), 1, "the decoy has no literal %_\\");
    assert_eq!(
        (hits[0].hit.match_start, hits[0].hit.match_length),
        (27, 11)
    );
    assert_eq!(highlight(&hits[0]), "ÉCOLE 10%_\\");

    // S2-05: newest first, cut at the limit.
    let hits = search(&db, &registry, TOKEN, 2, None).expect("hits");
    assert_eq!(
        hits.iter()
            .map(|h| h.hit.message_id.as_str())
            .collect::<Vec<_>>(),
        ["sibling", "decoy"]
    );
    assert_eq!(hits[1].bot_id.as_deref(), Some("b"));

    // S2-06: one conversation only.
    let hits = search(&db, &registry, TOKEN, 40, Some("a-main")).expect("hits");
    assert_eq!(
        hits.iter()
            .map(|h| h.hit.message_id.as_str())
            .collect::<Vec<_>>(),
        ["literal"]
    );

    // S2-07: a query of white space finds nothing.
    assert!(
        search(&db, &registry, "   ", 40, None)
            .expect("hits")
            .is_empty()
    );

    // S2-08: a conversation no bot or room has.
    assert!(search(&db, &registry, TOKEN, 40, Some("slice2-missing")).is_none());
}

#[test]
fn a_search_hit_is_serialized_with_the_fields_and_order_of_the_original() {
    let db = MessageDb::open_in_memory().expect("db");
    let registry = scenario(&db);
    let hits = search(&db, &registry, "울역", 40, None).expect("hits");
    assert_eq!(
        serde_json::to_string(&hits[0]).expect("JSON"),
        format!(
            "{{\"threadId\":\"a-main\",\"messageId\":\"literal\",\"at\":1020,\"role\":\"user\",\"kind\":\"text\",\"snippet\":{},\"matchStart\":20,\"matchLength\":2,\"botId\":\"a\",\"name\":\"Slice2 Probe A\",\"task\":{},\"onActivePath\":true}}",
            serde_json::to_string(LITERAL).unwrap(),
            serde_json::to_string(LITERAL).unwrap(),
        )
    );
}

#[test]
fn a_message_off_the_active_path_is_found_and_marked() {
    let db = MessageDb::open_in_memory().expect("db");
    let registry = scenario(&db);
    // A second answer to the same question: the first reply is now on an inactive branch.
    db.append_message(
        "a-main",
        &message(
            "literal-retry",
            2_000,
            Some("literal"),
            "bot",
            "text",
            Some("hello again from fake claude"),
        ),
    )
    .expect("append");
    let hits = search(&db, &registry, "from fake claude", 40, Some("a-main")).expect("hits");
    let on_path: Vec<(&str, bool)> = hits
        .iter()
        .map(|h| (h.hit.message_id.as_str(), h.on_active_path))
        .collect();
    assert_eq!(on_path, [("literal-retry", true), ("literal-reply", false)]);
}

#[test]
fn s2_09_to_12_pages_around_before_and_unknown_cursor() {
    let db = MessageDb::open_in_memory().expect("db");
    scenario(&db);
    let history = History::new(&db, std::env::temp_dir().join("orb-no-legacy-files"));
    let ids = |page: &openmausbot_storage::history::HistoryPage| {
        page.messages
            .iter()
            .map(|m| m.id().to_string())
            .collect::<Vec<_>>()
    };

    // S2-09: the page of one message around the literal; an earlier message exists.
    let page = history
        .around("a-main", "literal", 1)
        .expect("read")
        .expect("a page");
    assert_eq!(ids(&page), ["literal"]);
    assert!(page.has_more);
    assert_eq!(page.active_leaf_id.as_deref(), Some("literal-reply"));

    // S2-10: the one message before it, and nothing earlier.
    let page = history
        .before("a-main", "literal", 1)
        .expect("read")
        .expect("a page");
    assert_eq!(ids(&page), ["a-intro"]);
    assert!(!page.has_more);

    // S2-11: an unknown cursor is no page at all, never the newest page.
    assert!(
        history
            .before("a-main", "slice2-missing", 50)
            .expect("read")
            .is_none()
    );
    assert!(
        history
            .around("a-main", "slice2-missing", 50)
            .expect("read")
            .is_none()
    );
    // A cursor from another conversation is unknown here.
    assert!(
        history
            .before("a-main", "decoy", 50)
            .expect("read")
            .is_none()
    );

    // The newest page, and a page size of zero.
    let page = history.tail("a-main", 2).expect("read");
    assert_eq!(ids(&page), ["literal", "literal-reply"]);
    assert!(page.has_more);
    let page = history.tail("a-main", 50).expect("read");
    assert_eq!(ids(&page), ["a-intro", "literal", "literal-reply"]);
    assert!(!page.has_more);
    let page = history.tail("a-main", 0).expect("read");
    assert!(page.messages.is_empty());
    assert!(page.has_more);
    assert_eq!(page.active_leaf_id.as_deref(), Some("literal-reply"));
    let page = history
        .around("a-main", "literal", 0)
        .expect("read")
        .expect("a page");
    assert!(page.messages.is_empty() && page.has_more);

    // A window is pushed back from either end of the conversation.
    let page = history
        .around("a-main", "a-intro", 2)
        .expect("read")
        .expect("a page");
    assert_eq!(ids(&page), ["a-intro", "literal"]);
    assert!(!page.has_more);
    let page = history
        .around("a-main", "literal-reply", 2)
        .expect("read")
        .expect("a page");
    assert_eq!(ids(&page), ["literal", "literal-reply"]);
    assert!(page.has_more);

    // A conversation with no rows.
    let page = history.tail("nobody", 50).expect("read");
    assert!(page.messages.is_empty() && !page.has_more && page.active_leaf_id.is_none());
}

#[test]
fn rows_from_before_parents_chain_on_a_full_load_only() {
    let db = MessageDb::open_in_memory().expect("db");
    for (id, at) in [("one", 1), ("two", 2), ("three", 3)] {
        let legacy = json!({ "id": id, "at": at, "role": "user", "kind": "text", "text": id });
        db.insert_message(
            "old",
            &Message::from_fields(legacy.as_object().cloned().unwrap()).unwrap(),
        )
        .expect("insert");
    }
    let history = History::new(&db, std::env::temp_dir().join("orb-no-legacy-files"));
    let page = history.tail("old", 2).expect("read");
    let wire = serde_json::to_value(&page).expect("JSON");
    assert_eq!(
        wire["messages"][0]["parentId"], "one",
        "chained onto a row outside the page"
    );
    assert_eq!(wire["messages"][1]["parentId"], "two");
    assert_eq!(wire["hasMore"], true);
    // No stored leaf: the last message is the leaf, and the chain makes every row part of the path.
    assert_eq!(wire["activeLeafId"], "three");
    assert_eq!(history.active_path_ids("old").expect("path").len(), 3);
}

#[test]
fn s2_14_recall_index_holds_cjk_per_character_and_hangul_whole() {
    let db = MessageDb::open_in_memory().expect("db");
    scenario(&db);
    assert_eq!(cjk_search_text(Some("서울역")), None);
    assert_eq!(cjk_search_text(None), None);
    assert_eq!(cjk_token_parts("東京都").bigrams, ["東京", "京都"]);

    let (display, indexed): (String, Option<String>) = db
        .connection()
        .query_row(
            "SELECT text, search_text FROM messages WHERE thread_id = 'a-main' AND id = 'literal'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("row");
    assert_eq!(display, LITERAL);
    let indexed = indexed.expect("the indexed form");
    assert_eq!(
        indexed,
        "OmbStorageProbe 🚇 서울역 東\u{200b}京\u{200b}都 ÉCOLE 10%_\\ fee"
    );
    assert_eq!(without_search_marks(&indexed), LITERAL);

    let matches = |term: &str| -> bool {
        db.connection()
            .query_row(
                "SELECT count(*) FROM messages_fts JOIN messages m ON m.rowid = messages_fts.rowid WHERE messages_fts MATCH ? AND m.thread_id = 'a-main' AND m.id = 'literal'",
                [fts_phrase(term)],
                |row| row.get::<_, i64>(0),
            )
            .expect("fts")
            == 1
    };
    assert!(!matches("울역"), "the recall index has whole Hangul words");
    assert!(matches("서울역"));
    assert!(matches("東京都"));
}

#[test]
fn s2_15_to_18_bulk_delete_body_thread_deletion_and_reopen() {
    // S2-15, S2-16: the body. The cap counts ids before duplicates are dropped.
    assert_eq!(
        bulk_delete_thread_ids(&json!({ "threadIds": ["a-main", "a-main", "slice2-missing"] })),
        Ok(vec!["a-main".to_string(), "slice2-missing".to_string()])
    );
    let error = "threadIds must be 1-500 thread ids".to_string();
    assert_eq!(
        bulk_delete_thread_ids(&json!({ "threadIds": vec!["a-sibling"; 501] })),
        Err(error.clone())
    );
    assert_eq!(
        bulk_delete_thread_ids(&json!({ "threadIds": [] })),
        Err(error.clone())
    );
    assert_eq!(
        bulk_delete_thread_ids(&json!({ "threadIds": ["x", ""] })),
        Err(error.clone())
    );
    assert_eq!(
        bulk_delete_thread_ids(&json!({ "threadIds": ["x", 7] })),
        Err(error)
    );
    assert_eq!(
        bulk_delete_thread_ids(&json!([])),
        Err("body must be a JSON object".to_string())
    );
    assert_eq!(
        bulk_delete_thread_ids(&json!({ "threadIds": vec!["t"; 500] })).map(|ids| ids.len()),
        Ok(1)
    );

    let dir = std::env::temp_dir().join(format!("orb-slice2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let file = dir.join("messages.db");
    {
        let db = MessageDb::open(&file).expect("db");
        assert_eq!(db.journal_mode().expect("mode"), "wal");
        let registry = scenario(&db);
        // S2-13: a fork keeps the anchor's id and text in its own rows.
        db.append_message(
            "a-fork",
            &message(
                "a-intro",
                1_010,
                None,
                "bot",
                "text",
                Some("Hi, I am Probe A."),
            ),
        )
        .expect("append");
        db.append_message(
            "a-fork",
            &message(
                "literal",
                1_020,
                Some("a-intro"),
                "user",
                "text",
                Some(LITERAL),
            ),
        )
        .expect("append");

        // A deletion whose registry save fails keeps every row.
        let kept = db.delete_threads(&["a-main".to_string()], || {
            Err(openmausbot_storage::StorageError::unsupported(
                "the registry save failed",
            ))
        });
        assert!(kept.is_err());
        assert_eq!(db.thread_rows("a-main").expect("rows").len(), 3);

        db.delete_threads(&["a-main".to_string()], || Ok(()))
            .expect("delete");
        assert!(db.thread_rows("a-main").expect("rows").is_empty());
        assert_eq!(db.stored_active_leaf("a-main").expect("leaf"), None);
        // The fork's copy survives and is what search finds now.
        let after = Registry::from_lists(
            vec![record(
                json!({ "id": "a", "name": "Slice2 Probe A", "threadId": "a-fork", "tasks": [
                { "threadId": "a-fork", "title": LITERAL }, { "threadId": "a-sibling", "title": "Slice2 Sibling" }] }),
            )],
            Vec::new(),
        );
        let hits = search(&db, &after, "서울역", 40, None).expect("hits");
        assert_eq!(
            hits.iter()
                .map(|h| h.hit.thread_id.as_str())
                .collect::<Vec<_>>(),
            ["a-fork"]
        );
        // The deleted rows left the recall index too.
        let indexed: i64 = db
            .connection()
            .query_row(
                "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH ?",
                [fts_phrase("東京都")],
                |row| row.get(0),
            )
            .expect("fts");
        assert_eq!(indexed, 1);
        drop(registry);
    }

    // S2-18: the same file opened again, by an owner and by a reader.
    for db in [
        MessageDb::open(&file).expect("owner"),
        MessageDb::open_read_only(&file).expect("reader"),
    ] {
        assert!(db.thread_rows("a-main").expect("rows").is_empty());
        let history = History::new(&db, &dir);
        let page = history.tail("a-fork", 50).expect("read");
        assert_eq!(
            page.messages.last().map(|m| (m.id(), m.str_field("text"))),
            Some(("literal", Some(LITERAL)))
        );
    }
    let reader = MessageDb::open_read_only(&file).expect("reader");
    assert!(
        reader
            .append_message("x", &message("m", 1, None, "user", "text", Some("no")))
            .is_err()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file).expect("meta").permissions().mode() & 0o777,
            0o600
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
