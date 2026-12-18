//! Message search (`server/message-search-query.ts`) and what `GET /api/search` adds to each hit
//! (`server/routes/threads.ts`).
//!
//! A substring search over lowercased text, not the FTS5 index: `울역` finds `서울역`. Offsets are
//! JavaScript string offsets (UTF-16 code units), and a snippet cut through a surrogate pair keeps
//! the lone half, as the original's `slice` does.

use std::collections::{HashMap, HashSet};

use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, params_from_iter};
use serde::Serialize;

use crate::db::MessageDb;
use crate::error::StorageError;
use crate::history::History;
use crate::js::{JsString, js_number, js_trim};
use crate::registry::Registry;

/// One match, as `searchMessagesInDatabase` returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(rename = "messageId")]
    pub message_id: String,
    pub at: i64,
    pub role: String,
    pub kind: String,
    pub snippet: JsString,
    #[serde(rename = "matchStart")]
    pub match_start: usize,
    #[serde(rename = "matchLength")]
    pub match_length: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

/// A hit as `GET /api/search` answers it: with the bot or room it is in, that thread's title, and
/// whether the message is on the conversation's active path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShownHit {
    #[serde(flatten)]
    pub hit: SearchHit,
    #[serde(rename = "botId", skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(rename = "groupId", skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub name: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<serde_json::Value>,
    #[serde(rename = "onActivePath")]
    pub on_active_path: bool,
}

/// `matchSpan(text, needle)`: where `needle` (already lowercase) is in `text`, in code units of `text`.
/// Lowercasing can change a string's length (`İ` becomes two units), so the offset found in the
/// lowercased text is walked back onto the original.
pub fn match_span(text: &JsString, needle: &JsString) -> Option<(usize, usize)> {
    let folded = text.to_lowercase();
    let hit = folded.index_of(needle)?;
    if folded.len() == text.len() {
        return Some((hit, needle.len()));
    }
    let (mut at, mut folded_at) = (0usize, 0usize);
    let mut start: Option<usize> = None;
    for (length, folded_length) in text.code_points() {
        let next = at + length;
        let folded_next = folded_at + folded_length;
        if start.is_none() && hit < folded_next {
            start = Some(at);
        }
        if hit + needle.len() <= folded_next {
            let start = start?;
            return Some((start, next - start));
        }
        at = next;
        folded_at = folded_next;
    }
    None
}

/// The `omb_search_lower` function the search statement calls: SQLite's own `lower()` folds ASCII
/// only, and the query is lowercased by Unicode's rules.
pub fn register_search_functions(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function(
        "omb_search_lower",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| match ctx.get_raw(0) {
            // `typeof value === "string" ? value.toLowerCase() : null`
            ValueRef::Text(text) => Ok(std::str::from_utf8(text).ok().map(str::to_lowercase)),
            _ => Ok(None),
        },
    )
}

/// `%${needle.replace(/([\\%_])/g, "\\$1")}%`
fn like_pattern(needle: &str) -> String {
    let mut out = String::with_capacity(needle.len() + 4);
    out.push('%');
    for c in needle.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

fn text_column(
    row: &rusqlite::Row<'_>,
    index: usize,
    what: &str,
) -> Result<Option<String>, StorageError> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(None),
        ValueRef::Text(text) => Ok(Some(String::from_utf8_lossy(text).into_owned())),
        _ => Err(StorageError::unsupported(format!(
            "a message's {what} is not text"
        ))),
    }
}

/// `searchMessagesInDatabase(database, query, limit, threadId)`.
pub fn search_messages(
    db: &MessageDb,
    query: &str,
    limit: u32,
    thread_id: Option<&str>,
) -> Result<Vec<SearchHit>, StorageError> {
    let needle = js_trim(query).to_lowercase();
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let pattern = like_pattern(&needle);
    let scope = if thread_id.is_some() {
        "thread_id = ? AND "
    } else {
        ""
    };
    let sql = format!(
        "SELECT thread_id, id, at, role, kind, text, json_extract(json, '$.tool.name') AS tool_name, json_extract(json, '$.from.name') AS from_name FROM messages \
         WHERE {scope}((kind = 'text' AND text IS NOT NULL AND omb_search_lower(text) LIKE ? ESCAPE '\\') \
            OR (kind = 'activity' AND tool_name IS NOT NULL AND omb_search_lower(tool_name) LIKE ? ESCAPE '\\')) \
         ORDER BY at DESC LIMIT ?"
    );
    let mut bind: Vec<SqlValue> = Vec::with_capacity(4);
    if let Some(thread_id) = thread_id {
        bind.push(SqlValue::Text(thread_id.to_string()));
    }
    bind.push(SqlValue::Text(pattern.clone()));
    bind.push(SqlValue::Text(pattern));
    bind.push(SqlValue::Integer(i64::from(limit)));

    let needle = JsString::from(needle.as_str());
    let folded = needle.collapse_whitespace();
    let ellipsis = JsString::from("…");
    let nothing = JsString::default();

    let mut statement = db.connection().prepare_cached(&sql)?;
    let mut rows = statement.query(params_from_iter(bind))?;
    let mut hits = Vec::new();
    while let Some(row) = rows.next()? {
        let kind: String = row.get(4)?;
        let text = text_column(row, 5, "text")?;
        let tool_name = text_column(row, 6, "tool name")?;
        // `row.from_name ? { from: row.from_name } : {}`
        let from = text_column(row, 7, "sender name")?.filter(|name| !name.is_empty());
        let haystack = JsString::from(
            if kind == "activity" { tool_name } else { text }
                .unwrap_or_default()
                .as_str(),
        );
        let (hit_start, hit_length) = match_span(&haystack, &needle).unwrap_or((0, 0));
        let start = hit_start.saturating_sub(60);
        let end = haystack.len().min(hit_start + hit_length + 90);
        let head = if start > 0 { &ellipsis } else { &nothing };
        let tail = if end < haystack.len() {
            &ellipsis
        } else {
            &nothing
        };
        let body = haystack.slice(start, end).collapse_whitespace().trim();
        let snippet = JsString::concat(&[head, &body, tail]);
        let (match_start, match_length) = match_span(&snippet, &folded).unwrap_or((head.len(), 0));
        hits.push(SearchHit {
            thread_id: row.get(0)?,
            message_id: row.get(1)?,
            at: row.get(2)?,
            role: row.get(3)?,
            kind,
            snippet,
            match_start,
            match_length,
            from,
        });
    }
    Ok(hits)
}

/// The `limit` of `GET /api/search`:
/// `rawLimit ? Math.min(Math.max(Number(rawLimit) || 0, 1), 100) : 40`.
///
/// `None` when the result is not a whole number (`limit=2.5`): the original hands that to SQLite as
/// it is, and what SQLite then answers is not ported.
pub fn search_limit(raw: Option<&str>) -> Option<u32> {
    let Some(raw) = raw.filter(|raw| !raw.is_empty()) else {
        return Some(40);
    };
    let number = js_number(raw);
    let number = if number.is_nan() { 0.0 } else { number };
    let clamped = number.clamp(1.0, 100.0);
    (clamped.fract() == 0.0).then_some(clamped as u32)
}

/// `GET /api/search` for a viewer who sees everything: the owner of a personal place.
///
/// Returns `None` for a `thread_id` no bot or room has (the route answers 404 "no such
/// conversation"). A hit in a conversation no bot or room has any more is left out.
pub fn search_for_owner(
    db: &MessageDb,
    history: &History<'_>,
    registry: &Registry,
    query: &str,
    limit: u32,
    thread_id: Option<&str>,
) -> Result<Option<Vec<ShownHit>>, StorageError> {
    search_for_viewer(db, history, registry, query, limit, thread_id, true, |_| {
        true
    })
}

/// `GET /api/search` for any viewer (`server/routes/threads.ts:513-562`).
///
/// When `sees_everything` is false, SQLite over-fetches `min(limit * 10, 1_000)` rows so
/// post-filtering by `can_see_thread` (`visible.thread(hit.threadId)`) still fills up to `limit`
/// visible hits identically to the original.
///
/// Returns `None` when `thread_id` is absent from `registry` or hidden from the viewer (the route
/// answers `404 {"error":"no such conversation"}`). A hit in a conversation no bot or room has any
/// more is left out.
#[allow(clippy::too_many_arguments)]
pub fn search_for_viewer(
    db: &MessageDb,
    history: &History<'_>,
    registry: &Registry,
    query: &str,
    limit: u32,
    thread_id: Option<&str>,
    sees_everything: bool,
    mut can_see_thread: impl FnMut(&str) -> bool,
) -> Result<Option<Vec<ShownHit>>, StorageError> {
    if let Some(thread_id) = thread_id
        && (!registry.has_thread(thread_id) || !can_see_thread(thread_id))
    {
        return Ok(None);
    }
    let fetch_limit = if sees_everything {
        limit
    } else {
        limit.saturating_mul(10).min(1_000)
    };
    let found = search_messages(db, query, fetch_limit, thread_id)?;
    let mut active_paths: HashMap<String, HashSet<String>> = HashMap::new();
    let mut shown = Vec::with_capacity(found.len().min(limit as usize));
    for hit in found
        .into_iter()
        .filter(|hit| can_see_thread(&hit.thread_id))
        .take(limit as usize)
    {
        let bot = registry.bot_by_thread(&hit.thread_id);
        let group = if bot.is_some() {
            None
        } else {
            registry.group_by_thread(&hit.thread_id)
        };
        let Some(owner) = bot.or(group) else {
            continue;
        };
        if !active_paths.contains_key(&hit.thread_id) {
            active_paths.insert(
                hit.thread_id.clone(),
                history.active_path_ids(&hit.thread_id)?,
            );
        }
        let on_active_path = active_paths
            .get(&hit.thread_id)
            .is_some_and(|ids| ids.contains(&hit.message_id));
        let owner_id = owner
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let task = match bot {
            Some(bot) => registry.task_by_thread(bot, &hit.thread_id),
            None => registry.group_task_by_thread(owner, &hit.thread_id),
        };
        let (Some(owner_id), Some(name)) = (owner_id, owner.get("name")) else {
            return Err(StorageError::unsupported(
                "a bot or room record has no id or name",
            ));
        };
        shown.push(ShownHit {
            bot_id: bot.is_some().then(|| owner_id.clone()),
            group_id: bot.is_none().then_some(owner_id),
            name: name.clone(),
            // `task?.title`: left out when there is no thread record or it has no title.
            task: task.and_then(|task| task.get("title")).cloned(),
            on_active_path,
            hit,
        });
    }
    Ok(Some(shown))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str, needle: &str) -> Option<(usize, usize)> {
        match_span(&JsString::from(text), &JsString::from(needle))
    }

    #[test]
    fn offsets_are_utf16_code_units() {
        // 🚇 is two code units, so 울역 starts at 20.
        assert_eq!(
            span("OmbStorageProbe 🚇 서울역 東京都", "울역"),
            Some((20, 2))
        );
        assert_eq!(span("ÉCOLE", "école"), Some((0, 5)));
        assert_eq!(span("abc", "x"), None);
    }

    #[test]
    fn a_match_is_walked_back_when_lowercasing_changes_length() {
        // İ (U+0130) lowercases to i + U+0307: two units for one.
        assert_eq!(span("İx", "x"), Some((1, 1)));
        assert_eq!(span("aİb", "i\u{307}b"), Some((1, 2)));
    }

    #[test]
    fn the_search_limit_is_clamped_as_the_route_clamps_it() {
        assert_eq!(search_limit(None), Some(40));
        assert_eq!(search_limit(Some("")), Some(40));
        assert_eq!(search_limit(Some("2")), Some(2));
        assert_eq!(search_limit(Some("0")), Some(1));
        assert_eq!(search_limit(Some("-5")), Some(1));
        assert_eq!(search_limit(Some("abc")), Some(1));
        assert_eq!(search_limit(Some("1000")), Some(100));
        assert_eq!(search_limit(Some("1e1")), Some(10));
        assert_eq!(search_limit(Some("Infinity")), Some(100));
        assert_eq!(search_limit(Some("2.5")), None);
    }

    #[test]
    fn like_wildcards_are_literal() {
        assert_eq!(like_pattern("10%_\\"), "%10\\%\\_\\\\%");
    }

    #[test]
    fn search_for_viewer_overfetches_and_filters_hidden_threads() {
        let dir = std::env::temp_dir().join(format!(
            "orb-search-viewer-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = MessageDb::open(dir.join("messages.db")).unwrap();
        let insert = |thread: &str, id: &str, at: i64, text: &str| {
            let raw = serde_json::json!({
                "id": id,
                "at": at,
                "role": "user",
                "kind": "text",
                "text": text,
                "parentId": null,
            })
            .to_string();
            db.append_message(thread, &crate::message::Message::from_stored(raw).unwrap())
                .unwrap();
        };
        insert("t-vis", "m-vis", 100, "🚇 서울역 공개");
        for i in 0..8_i64 {
            insert("t-hid", &format!("m-hid-{i}"), 200 + i, "🚇 서울역 비공개");
        }
        let registry = Registry::from_lists(
            vec![
                serde_json::json!({ "id": "b-vis", "name": "Vis", "threadId": "t-vis", "tasks": [{ "threadId": "t-vis", "title": "Main" }] })
                    .as_object()
                    .unwrap()
                    .clone(),
                serde_json::json!({ "id": "b-hid", "name": "Hid", "threadId": "t-hid", "tasks": [{ "threadId": "t-hid", "title": "Secret" }] })
                    .as_object()
                    .unwrap()
                    .clone(),
            ],
            Vec::new(),
        );
        let history = History::new(&db, &dir);

        // Hidden thread scope returns None (404).
        assert!(
            search_for_viewer(
                &db,
                &history,
                &registry,
                "울역",
                5,
                Some("t-hid"),
                false,
                |tid| tid == "t-vis",
            )
            .unwrap()
            .is_none()
        );

        // With 8 newer hidden hits and limit=1, `sees_everything=false` over-fetches 10 rows and
        // still returns the visible hit with exact UTF-16 offset (`🚇`(0..2) ' '(2) '서'(3) '울'(4)).
        let hits = search_for_viewer(&db, &history, &registry, "울역", 1, None, false, |tid| {
            tid == "t-vis"
        })
        .unwrap()
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].hit.thread_id, "t-vis");
        assert_eq!(hits[0].hit.match_start, 4);
        assert_eq!(hits[0].hit.match_length, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
