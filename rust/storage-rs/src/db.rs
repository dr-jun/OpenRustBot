//! `messages.db` as OpenMausBot v0.1.177 keeps it (`server/message-db.ts`): the same tables, indexes,
//! view, FTS5 index and triggers, created by the same statements in the same order, so a file made
//! here and a file made by the original have the same `sqlite_master` and either program opens the
//! other's.
//!
//! A message's parent and a conversation's active leaf are ids inside the conversation's own rows:
//! every lookup here is keyed by `(thread_id, id)`, so neither can point into another conversation.
//! The original declares no foreign keys for this and neither does this port; a schema that added
//! them would make the original's own thread deletion fail on a file created here.

use std::path::Path;

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::cjk::{SearchIndexSpec, cjk_search_text, ensure_search_index};
use crate::error::StorageError;
use crate::message::Message;
use crate::search::register_search_functions;

const WORK_KINDS: &str = "kind IN ('activity', 'digest', 'options')";
const CARD_KINDS: &str = "kind IN ('secret', 'signin', 'connector')";
const FAILED_CALL: &str = "kind = 'activity' AND instr(json, '\"ok\":false') > 0";
const ORDERING_ROW: &str = "((role = 'user' AND json_extract(json, '$.peerAsk') IS NULL) OR (role = 'bot' AND kind = 'text' AND (json_extract(json, '$.turnTerminal') = 1 OR json_extract(json, '$.turnId') IS NULL)))";
const ORDERING_AT: &str = "COALESCE(json_extract(json, '$.turnCompletedAt'), at)";

/// The original's schema text, indentation included: SQLite stores a `CREATE` statement as written.
fn schema_sql() -> String {
    format!(
        "
    CREATE TABLE IF NOT EXISTS messages (
      thread_id TEXT NOT NULL,
      id TEXT NOT NULL,
      at INTEGER NOT NULL,
      role TEXT NOT NULL,
      kind TEXT NOT NULL,
      text TEXT,
      json TEXT NOT NULL,
      PRIMARY KEY (thread_id, id)
    );
    CREATE INDEX IF NOT EXISTS messages_thread ON messages(thread_id);
    -- The primary key has no time column, so newest-per-thread reads need this index.
    CREATE INDEX IF NOT EXISTS messages_thread_at ON messages(thread_id, at);
    -- Partial, so no other query's plan can move onto them: only a statement that repeats the WHERE may use one.
    CREATE INDEX IF NOT EXISTS messages_thread_bot_text ON messages(thread_id, at) WHERE kind = 'text' AND role = 'bot' AND text IS NOT NULL;
    CREATE INDEX IF NOT EXISTS messages_thread_order ON messages(thread_id, {ORDERING_AT}) WHERE {ORDERING_ROW};
    CREATE INDEX IF NOT EXISTS messages_work_at ON messages(kind, at) WHERE {WORK_KINDS};
    CREATE INDEX IF NOT EXISTS messages_cards_at ON messages(kind, at) WHERE {CARD_KINDS};
    CREATE INDEX IF NOT EXISTS messages_failed_at ON messages(at) WHERE {FAILED_CALL};
    -- For the periodic scans, whose WHERE clauses no index above repeats.
    CREATE INDEX IF NOT EXISTS messages_goal_run ON messages(at) WHERE kind = 'goal.run';
    CREATE INDEX IF NOT EXISTS messages_app ON messages(at) WHERE kind = 'app';
    CREATE INDEX IF NOT EXISTS messages_open_rescue ON messages(at) WHERE kind = 'activity' AND json_extract(json, '$.tool.rescue') IS NOT NULL AND json_extract(json, '$.tool.rescue.settled') IS NULL AND json_extract(json, '$.tool.rescue.over') IS NULL;
    CREATE TABLE IF NOT EXISTS thread_state (
      thread_id TEXT PRIMARY KEY,
      active_leaf_id TEXT
    );
    CREATE TABLE IF NOT EXISTS chat_followups (
      id TEXT PRIMARY KEY,
      kind TEXT NOT NULL,
      owner_id TEXT NOT NULL,
      thread_id TEXT NOT NULL,
      send_id TEXT,
      status TEXT NOT NULL,
      payload TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS chat_followups_receipt ON chat_followups(kind, owner_id, thread_id, send_id);
    CREATE TABLE IF NOT EXISTS command_receipts (
      kind TEXT NOT NULL,
      key TEXT NOT NULL,
      at INTEGER NOT NULL,
      result TEXT NOT NULL,
      PRIMARY KEY (kind, key)
    );
    CREATE TABLE IF NOT EXISTS notification_log (
      id TEXT PRIMARY KEY,
      at INTEGER NOT NULL,
      kind TEXT NOT NULL,
      bot_id TEXT NOT NULL,
      bot_name TEXT NOT NULL,
      thread_id TEXT NOT NULL,
      group_id TEXT,
      title TEXT NOT NULL,
      body TEXT NOT NULL,
      avatar_url TEXT,
      read INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS notification_log_at ON notification_log(at);
  "
    )
}

const MEMORY_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS memory_files (
      bot_id TEXT NOT NULL,
      path TEXT NOT NULL,
      text TEXT NOT NULL,
      mtime_ms INTEGER NOT NULL,
      bytes INTEGER NOT NULL,
      PRIMARY KEY (bot_id, path)
    );
  ";

// INSERT OR REPLACE skips the delete trigger (SQLite fires it only with recursive triggers on), so
// upsert to keep FTS in step.
const UPSERT_MESSAGE: &str = "INSERT INTO messages (thread_id, id, at, role, kind, text, json, search_text) VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
     ON CONFLICT(thread_id, id) DO UPDATE SET at = excluded.at, role = excluded.role, kind = excluded.kind, \
     text = excluded.text, json = excluded.json, search_text = excluded.search_text";

fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What a message's row holds beside its JSON.
struct MessageRow {
    id: String,
    at: SqlValue,
    role: String,
    kind: String,
    text: Option<String>,
    json: String,
    search_text: Option<String>,
}

fn message_row(message: &Message) -> Result<MessageRow, StorageError> {
    let text_field = |key: &str| {
        message
            .str_field(key)
            .map(str::to_string)
            .ok_or_else(|| StorageError::unsupported(format!("a message needs a string {key}")))
    };
    let at = match message.get("at").and_then(serde_json::Value::as_number) {
        Some(number) => match (number.as_i64(), number.as_f64()) {
            (Some(integer), _) => SqlValue::Integer(integer),
            (None, Some(real)) => SqlValue::Real(real),
            (None, None) => {
                return Err(StorageError::unsupported(
                    "a message's time is out of range",
                ));
            }
        },
        None => return Err(StorageError::unsupported("a message needs a numeric at")),
    };
    // `message.text ?? null`, then `cjkSearchText(message.text)`.
    let text = match message.get("text") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(StorageError::unsupported(
                "a message's text is not a string",
            ));
        }
    };
    Ok(MessageRow {
        id: message.id().to_string(),
        at,
        role: text_field("role")?,
        kind: text_field("kind")?,
        search_text: cjk_search_text(text.as_deref()),
        text,
        json: message.to_stored_json()?,
    })
}

pub struct MessageDb {
    conn: Connection,
    read_only: bool,
}

impl MessageDb {
    /// Opens `messages.db` as its owner: creates the file owner-only, and creates or migrates the schema
    /// as `open()` in `server/message-db.ts` does. Only one process may own a data directory; while the
    /// original runs on it, Rust reads it with [`MessageDb::open_read_only`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            create_private_dir(parent)?;
        }
        // Transcripts are private: owner-only mode at creation, also repairing an existing file's permissive umask.
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)?;
        make_owner_only(path);
        let conn = Connection::open(path)?;
        Self::own(conn)
    }

    /// A database in memory with the full schema.
    pub fn open_in_memory() -> Result<Self, StorageError> {
        Self::own(Connection::open_in_memory()?)
    }

    fn own(conn: Connection) -> Result<Self, StorageError> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(&schema_sql())?;
        for added in ["for_person", "read_by"] {
            if !has_column(&conn, "notification_log", added)? {
                conn.execute_batch(&format!(
                    "ALTER TABLE notification_log ADD COLUMN {added} TEXT"
                ))?;
            }
        }
        ensure_search_index(
            &conn,
            &SearchIndexSpec {
                table: "messages",
                fts: "messages_fts",
                view: "messages_search",
                trigger_prefix: "messages_fts",
            },
        )?;
        conn.execute_batch(MEMORY_SCHEMA_SQL)?;
        ensure_search_index(
            &conn,
            &SearchIndexSpec {
                table: "memory_files",
                fts: "memory_fts",
                view: "memory_search",
                trigger_prefix: "memory_fts",
            },
        )?;
        register_search_functions(&conn)?;
        Ok(Self {
            conn,
            read_only: false,
        })
    }

    /// Opens a `messages.db` another process owns, for reading only: no file is created, no statement
    /// changes the schema, and every read is one statement in its own snapshot, so the owner's
    /// checkpoints are never held back.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        conn.pragma_update(None, "query_only", "ON")?;
        register_search_functions(&conn)?;
        Ok(Self {
            conn,
            read_only: true,
        })
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn journal_mode(&self) -> Result<String, StorageError> {
        Ok(self
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))?)
    }

    // ---- reads ---------------------------------------------------------------------------------

    /// `readStoredActiveLeaf`.
    pub fn stored_active_leaf(&self, thread_id: &str) -> Result<Option<String>, StorageError> {
        let leaf: Option<Option<String>> = self
            .conn
            .prepare_cached("SELECT active_leaf_id FROM thread_state WHERE thread_id = ?")?
            .query_row([thread_id], |row| row.get(0))
            .optional()?;
        Ok(leaf.flatten())
    }

    /// `lastMessageId` (`server/thread-history.ts`).
    pub fn last_message_id(&self, thread_id: &str) -> Result<Option<String>, StorageError> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT id FROM messages WHERE thread_id = ? ORDER BY rowid DESC LIMIT 1",
            )?
            .query_row([thread_id], |row| row.get(0))
            .optional()?)
    }

    /// The row number of one message of a conversation.
    pub fn message_rowid(
        &self,
        thread_id: &str,
        message_id: &str,
    ) -> Result<Option<i64>, StorageError> {
        Ok(self
            .conn
            .prepare_cached("SELECT rowid FROM messages WHERE thread_id = ? AND id = ?")?
            .query_row([thread_id, message_id], |row| row.get(0))
            .optional()?)
    }

    /// `readMessage`.
    pub fn read_message(
        &self,
        thread_id: &str,
        message_id: &str,
    ) -> Result<Option<Message>, StorageError> {
        let json: Option<String> = self
            .conn
            .prepare_cached("SELECT json FROM messages WHERE thread_id = ? AND id = ?")?
            .query_row([thread_id, message_id], |row| row.get(0))
            .optional()?;
        json.map(Message::from_stored).transpose()
    }

    fn messages(
        &self,
        sql: &str,
        bind: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<Message>, StorageError> {
        let mut statement = self.conn.prepare_cached(sql)?;
        let mut rows = statement.query(bind)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(Message::from_stored(row.get(0)?)?);
        }
        Ok(out)
    }

    /// Every row of a conversation, oldest first: the order rows were written in.
    pub fn thread_rows(&self, thread_id: &str) -> Result<Vec<Message>, StorageError> {
        self.messages(
            "SELECT json FROM messages WHERE thread_id = ? ORDER BY rowid",
            &[&thread_id],
        )
    }

    /// The newest `count` rows of a conversation, newest first.
    pub fn newest_rows(&self, thread_id: &str, count: i64) -> Result<Vec<Message>, StorageError> {
        self.messages(
            "SELECT json FROM messages WHERE thread_id = ? ORDER BY rowid DESC LIMIT ?",
            &[&thread_id, &count],
        )
    }

    /// The `count` rows before row `rowid`, newest first.
    pub fn earlier_rows(
        &self,
        thread_id: &str,
        rowid: i64,
        count: i64,
    ) -> Result<Vec<Message>, StorageError> {
        self.messages(
            "SELECT json FROM messages WHERE thread_id = ? AND rowid < ? ORDER BY rowid DESC LIMIT ?",
            &[&thread_id, &rowid, &count],
        )
    }

    /// The `count` rows from row `rowid` on, oldest first.
    pub fn later_rows(
        &self,
        thread_id: &str,
        rowid: i64,
        count: i64,
    ) -> Result<Vec<Message>, StorageError> {
        self.messages(
            "SELECT json FROM messages WHERE thread_id = ? AND rowid >= ? ORDER BY rowid LIMIT ?",
            &[&thread_id, &rowid, &count],
        )
    }

    // ---- writes (the owner only) -----------------------------------------------------------------

    fn transaction<T>(
        &self,
        run: impl FnOnce() -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        match run() {
            Ok(value) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(value)
            }
            Err(error) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    /// `insertMessage`: the row is written, or rewritten when the conversation has the id already.
    pub fn insert_message(&self, thread_id: &str, message: &Message) -> Result<(), StorageError> {
        let row = message_row(message)?;
        self.conn.prepare_cached(UPSERT_MESSAGE)?.execute(params![
            thread_id,
            row.id,
            row.at,
            row.role,
            row.kind,
            row.text,
            row.json,
            row.search_text
        ])?;
        Ok(())
    }

    /// `setActiveLeaf`.
    pub fn set_active_leaf(
        &self,
        thread_id: &str,
        leaf_id: Option<&str>,
    ) -> Result<(), StorageError> {
        self.conn
            .prepare_cached(
                "INSERT INTO thread_state (thread_id, active_leaf_id) VALUES (?, ?) ON CONFLICT(thread_id) DO UPDATE SET active_leaf_id = excluded.active_leaf_id",
            )?
            .execute(params![thread_id, leaf_id])?;
        Ok(())
    }

    /// `appendMessage`: the new row and the active leaf moving onto it commit together.
    pub fn append_message(&self, thread_id: &str, message: &Message) -> Result<(), StorageError> {
        self.transaction(|| {
            self.insert_message(thread_id, message)?;
            self.set_active_leaf(thread_id, Some(message.id()))
        })
    }

    /// `updateMessage`.
    pub fn update_message(&self, thread_id: &str, message: &Message) -> Result<(), StorageError> {
        let row = message_row(message)?;
        self.conn
            .prepare_cached(
                "UPDATE messages SET at = ?, role = ?, kind = ?, text = ?, json = ?, search_text = ? WHERE thread_id = ? AND id = ?",
            )?
            .execute(params![row.at, row.role, row.kind, row.text, row.json, row.search_text, thread_id, row.id])?;
        Ok(())
    }

    /// `readCommandReceipt` (`server/message-db.ts:246-251`).
    pub fn read_command_receipt(
        &self,
        kind: &str,
        key: &str,
    ) -> Result<Option<StoredCommandReceipt>, StorageError> {
        let row = self
            .conn
            .prepare_cached(
                "SELECT kind, key, at, result FROM command_receipts WHERE kind = ? AND key = ?",
            )?
            .query_row(params![kind, key], |r| {
                Ok(StoredCommandReceipt {
                    kind: r.get(0)?,
                    key: r.get(1)?,
                    at: r.get(2)?,
                    result: r.get(3)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// `withCommandReceipt` (`server/message-db.ts:254-271`): commits `apply`'s writes and the
    /// receipt in one `BEGIN IMMEDIATE` transaction; returns `(result_json, replayed)`.
    pub fn with_command_receipt(
        &self,
        kind: &str,
        key: &str,
        at: i64,
        apply: impl FnOnce() -> Result<String, StorageError>,
    ) -> Result<(String, bool), StorageError> {
        self.transaction(|| {
            let existing: Option<String> = self
                .conn
                .prepare_cached("SELECT result FROM command_receipts WHERE kind = ? AND key = ?")?
                .query_row(params![kind, key], |r| r.get(0))
                .optional()?;
            if let Some(result) = existing {
                return Ok((result, true));
            }
            let result = apply()?;
            self.conn
                .prepare_cached(
                    "INSERT INTO command_receipts(kind, key, at, result) VALUES (?, ?, ?, ?)",
                )?
                .execute(params![kind, key, at, result])?;
            Ok((result, false))
        })
    }

    /// Updates a message and records its `command_receipts` row in one SQLite transaction
    /// (`store.patchMessage` with `command`, `server/store.ts:1251-1253`). Returns `(result_json, replayed)`.
    pub fn update_message_with_receipt(
        &self,
        thread_id: &str,
        message: &Message,
        kind: &str,
        key: &str,
        at: i64,
    ) -> Result<(String, bool), StorageError> {
        self.with_command_receipt(kind, key, at, || {
            self.update_message(thread_id, message)?;
            message.to_stored_json()
        })
    }

    /// `deleteThreads`: one transaction, synced before it returns, in which every listed conversation
    /// goes or none does; `before_commit` failing keeps them all.
    pub fn delete_threads(
        &self,
        thread_ids: &[String],
        before_commit: impl FnOnce() -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        self.conn.pragma_update(None, "synchronous", "FULL")?;
        let outcome = self.transaction(|| {
            for table in [
                "chat_followups",
                "messages",
                "thread_state",
                "notification_log",
            ] {
                let mut statement = self
                    .conn
                    .prepare_cached(&format!("DELETE FROM {table} WHERE thread_id = ?"))?;
                for thread_id in thread_ids {
                    statement.execute([thread_id])?;
                }
            }
            before_commit()
        });
        let restored = self.conn.pragma_update(None, "synchronous", "NORMAL");
        outcome?;
        Ok(restored?)
    }

    /// `importThread` without `relinked`: a fork's history and its leaf in one transaction, refused
    /// over a conversation that already has rows or a leaf.
    pub fn import_thread(
        &self,
        thread_id: &str,
        messages: &[Message],
        active_leaf_id: Option<&str>,
    ) -> Result<(), StorageError> {
        self.transaction(|| {
            let has_rows = self
                .conn
                .prepare_cached("SELECT 1 FROM messages WHERE thread_id = ? LIMIT 1")?
                .exists([thread_id])?;
            let has_state = self
                .conn
                .prepare_cached("SELECT 1 FROM thread_state WHERE thread_id = ?")?
                .exists([thread_id])?;
            if has_rows || has_state {
                return Err(StorageError::unsupported(
                    "Cannot import over an existing conversation",
                ));
            }
            for message in messages {
                self.insert_message(thread_id, message)?;
            }
            self.set_active_leaf(thread_id, active_leaf_id)
        })
    }

    /// `insertNotificationLog`: the entry, then the feed cut back to its newest
    /// [`NOTIFICATION_LOG_LIMIT`].
    pub fn insert_notification(&self, entry: &NotificationEntry) -> Result<(), StorageError> {
        self.transaction(|| {
            self.conn
                .prepare_cached(
                    "INSERT INTO notification_log(id, at, kind, bot_id, bot_name, thread_id, group_id, title, body, avatar_url, for_person, read) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0)",
                )?
                .execute(params![
                    entry.id,
                    entry.at,
                    entry.kind,
                    entry.bot_id,
                    entry.bot_name,
                    entry.thread_id,
                    entry.group_id,
                    entry.title,
                    entry.body,
                    entry.avatar_url,
                    entry.for_person,
                ])?;
            self.conn
                .prepare_cached(
                    "DELETE FROM notification_log WHERE id NOT IN (SELECT id FROM notification_log ORDER BY at DESC, rowid DESC LIMIT ?)",
                )?
                .execute([NOTIFICATION_LOG_LIMIT])?;
            Ok(())
        })
    }

    /// `recentNotificationLog(limit)` for a reader who is nobody in particular (the owner): the
    /// newest entries first, with the feed's own read mark.
    pub fn recent_notifications(&self, limit: i64) -> Result<Vec<NotificationEntry>, StorageError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT id, at, kind, bot_id, bot_name, thread_id, group_id, title, body, avatar_url, for_person, read FROM notification_log ORDER BY at DESC, rowid DESC LIMIT ?",
        )?;
        let rows = statement.query_map([limit], |row| {
            Ok(NotificationEntry {
                id: row.get(0)?,
                at: row.get(1)?,
                kind: row.get(2)?,
                bot_id: row.get(3)?,
                bot_name: row.get(4)?,
                thread_id: row.get(5)?,
                group_id: row.get(6)?,
                title: row.get(7)?,
                body: row.get(8)?,
                avatar_url: row.get(9)?,
                for_person: row.get(10)?,
                read: row.get::<_, i64>(11)? != 0,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// `deleteBotMemoryFiles`: what the memory index holds of a bot's files.
    pub fn delete_bot_memory_files(&self, bot_id: &str) -> Result<(), StorageError> {
        self.conn
            .prepare_cached("DELETE FROM memory_files WHERE bot_id = ?")?
            .execute([bot_id])?;
        Ok(())
    }

    /// `markNotificationLogRead(ids)` for a reader who is nobody in particular: the feed's own mark.
    pub fn mark_notifications_read(&self, ids: &[String]) -> Result<(), StorageError> {
        let listed = serde_json::to_string(ids)
            .map_err(|error| StorageError::unsupported(error.to_string()))?;
        self.conn
            .prepare_cached(
                "UPDATE notification_log SET read = 1 WHERE read = 0 AND id IN (SELECT value FROM json_each(?))",
            )?
            .execute([listed])?;
        Ok(())
    }

    /// `threadsReferencing(fragment)` (`server/message-db.ts:686-690`).
    pub fn threads_referencing(&self, fragment: &str) -> Result<Vec<String>, StorageError> {
        if fragment.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn
            .prepare_cached("SELECT DISTINCT thread_id FROM messages WHERE instr(json, ?) > 0")?;
        let rows = stmt.query_map([fragment], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

/// One row of `command_receipts` (`StoredCommandReceipt`, `server/message-db.ts:241-245`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCommandReceipt {
    pub kind: String,
    pub key: String,
    pub at: i64,
    pub result: String,
}

/// `NOTIFICATION_LOG_LIMIT`: how many entries the notification feed keeps.
pub const NOTIFICATION_LOG_LIMIT: i64 = 500;

/// One row of `notification_log` (`NotificationLogEntry`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationEntry {
    pub id: String,
    pub at: i64,
    pub kind: String,
    pub bot_id: String,
    pub bot_name: String,
    pub thread_id: String,
    pub group_id: Option<String>,
    pub title: String,
    pub body: String,
    pub avatar_url: Option<String>,
    pub for_person: Option<String>,
    pub read: bool,
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn make_owner_only(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn command_receipt_updates_once_and_replays_without_overwriting() {
        let db = MessageDb::open_in_memory().unwrap();
        let initial = Message::from_stored(
            json!({ "id": "m1", "at": 100, "role": "bot", "kind": "activity", "tool": { "name": "Bash" } })
                .to_string(),
        )
        .unwrap();
        db.append_message("th-1", &initial).unwrap();
        assert!(
            db.read_command_receipt("hook.ingest", "k1")
                .unwrap()
                .is_none()
        );

        let first = Message::from_stored(
            json!({ "id": "m1", "at": 100, "role": "bot", "kind": "activity", "tool": { "name": "Bash", "fullResult": true } })
                .to_string(),
        )
        .unwrap();
        let (res1, rep1) = db
            .update_message_with_receipt("th-1", &first, "hook.ingest", "k1", 200)
            .unwrap();
        assert!(!rep1);
        assert!(res1.contains("\"fullResult\":true"));
        let stored = db
            .read_command_receipt("hook.ingest", "k1")
            .unwrap()
            .unwrap();
        assert_eq!(stored.at, 200);
        assert_eq!(stored.result, res1);

        let second = Message::from_stored(
            json!({ "id": "m1", "at": 100, "role": "bot", "kind": "activity", "tool": { "name": "Bash", "fullResult": false } })
                .to_string(),
        )
        .unwrap();
        let (res2, rep2) = db
            .update_message_with_receipt("th-1", &second, "hook.ingest", "k1", 300)
            .unwrap();
        assert!(rep2);
        assert_eq!(res2, res1);
        let loaded = db.read_message("th-1", "m1").unwrap().unwrap();
        assert_eq!(loaded.get("tool").unwrap()["fullResult"], json!(true));
    }
}
