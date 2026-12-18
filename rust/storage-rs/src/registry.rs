//! The bots, rooms and their threads as the original saves them: `bots.json` and `groups.json`, each
//! the whole list, rewritten whole (temp file, fsync, rename) before a create, a deletion, a rename
//! or a title change returns (`server/registry-store.ts`, `server/registry-save.ts`).
//!
//! This is the read side. Records are kept as parsed JSON: the original adds fields freely and a
//! reader that named them all would drop the ones it did not know.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Map, Value};

use crate::error::StorageError;
use crate::js::js_truthy;

pub type Record = Map<String, Value>;

/// Which file a list was read from: the original replaces the file on every save, so a different
/// identity means a different list.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    inode: u64,
}

fn stamp(path: &Path) -> std::io::Result<FileStamp> {
    let meta = std::fs::metadata(path)?;
    Ok(FileStamp {
        modified: meta.modified().ok(),
        len: meta.len(),
        #[cfg(unix)]
        inode: {
            use std::os::unix::fs::MetadataExt;
            meta.ino()
        },
    })
}

#[derive(Debug, Clone, Default)]
pub struct Registry {
    bots: Vec<Record>,
    groups: Vec<Record>,
}

fn records(text: &str, file: &str) -> Result<Vec<Record>, StorageError> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                Value::Object(record) => Ok(record),
                _ => Err(StorageError::unsupported(format!(
                    "{file} holds something that is not a record"
                ))),
            })
            .collect(),
        Ok(_) => Err(StorageError::unsupported(format!("{file} is not a list"))),
        Err(error) => Err(StorageError::unsupported(format!(
            "{file} does not parse: {error}"
        ))),
    }
}

fn threads_of(record: &Record) -> impl Iterator<Item = &Record> {
    record
        .get("tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

fn thread_id(record: &Record) -> Option<&str> {
    record.get("threadId").and_then(Value::as_str)
}

/// `bot.threadId === threadId || bot.tasks?.some((task) => task.threadId === threadId)`
/// (`server/thread-bot-index.ts`); a room is owned the same way.
fn owns(record: &Record, id: &str) -> bool {
    thread_id(record) == Some(id) || threads_of(record).any(|task| thread_id(task) == Some(id))
}

impl Registry {
    pub fn from_lists(bots: Vec<Record>, groups: Vec<Record>) -> Self {
        Self { bots, groups }
    }

    /// Reads both lists from a data directory. `bots.json` must be there and readable: nothing
    /// readable is never taken for "no bots". A missing `groups.json` is a place with no rooms yet.
    pub fn load(data_dir: impl AsRef<Path>) -> Result<Self, StorageError> {
        let data_dir = data_dir.as_ref();
        let bots = records(
            &std::fs::read_to_string(data_dir.join("bots.json"))?,
            "bots.json",
        )?;
        let groups = match std::fs::read_to_string(data_dir.join("groups.json")) {
            Ok(text) => records(&text, "groups.json")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self { bots, groups })
    }

    pub fn bots(&self) -> &[Record] {
        &self.bots
    }

    pub fn groups(&self) -> &[Record] {
        &self.groups
    }

    /// `Store.botByThread`: the first bot whose current thread or any of whose threads is `thread_id`.
    pub fn bot_by_thread(&self, thread_id: &str) -> Option<&Record> {
        self.bots.iter().find(|bot| owns(bot, thread_id))
    }

    /// `Store.groupByThread`.
    pub fn group_by_thread(&self, thread_id: &str) -> Option<&Record> {
        self.groups.iter().find(|group| owns(group, thread_id))
    }

    /// Whether any bot or room has this conversation: what answers "no such conversation".
    pub fn has_thread(&self, thread_id: &str) -> bool {
        self.bot_by_thread(thread_id).is_some() || self.group_by_thread(thread_id).is_some()
    }

    /// `Store.taskByThread(bot.id, threadId)`: the thread record among the bot's own threads.
    pub fn task_by_thread<'a>(&'a self, bot: &'a Record, thread: &str) -> Option<&'a Record> {
        // `this.own(botId)` is the first bot with that id, which is `bot` unless two share an id.
        let id = bot.get("id").and_then(Value::as_str);
        let own = self
            .bots
            .iter()
            .find(|candidate| candidate.get("id").and_then(Value::as_str) == id)
            .unwrap_or(bot);
        threads_of(own).find(|task| thread_id(task) == Some(thread))
    }

    /// `groupTaskByThread(group, threadId)`: a direct conversation has no threads of its own.
    pub fn group_task_by_thread<'a>(&self, group: &'a Record, thread: &str) -> Option<&'a Record> {
        if group.get("dm").is_some_and(js_truthy) {
            return None;
        }
        threads_of(group).find(|task| thread_id(task) == Some(thread))
    }
}

/// A [`Registry`] kept between requests and read again only when a file was replaced.
pub struct RegistryReader {
    data_dir: PathBuf,
    held: Option<(Option<FileStamp>, Option<FileStamp>, Registry)>,
}

impl RegistryReader {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            data_dir: data_dir.as_ref().to_path_buf(),
            held: None,
        }
    }

    pub fn current(&mut self) -> Result<&Registry, StorageError> {
        let stamps = (
            stamp(&self.data_dir.join("bots.json")).ok(),
            stamp(&self.data_dir.join("groups.json")).ok(),
        );
        let fresh = matches!(&self.held, Some((bots, groups, _)) if (bots, groups) == (&stamps.0, &stamps.1));
        if !fresh || stamps.0.is_none() {
            self.held = None;
            let registry = Registry::load(&self.data_dir)?;
            // Stamped before the read: a save landing in between is seen as a change next time.
            self.held = Some((stamps.0, stamps.1, registry));
        }
        match &self.held {
            Some((_, _, registry)) => Ok(registry),
            None => Err(StorageError::unsupported("the registry could not be read")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(value: Value) -> Record {
        value.as_object().cloned().expect("a record")
    }

    fn registry() -> Registry {
        Registry::from_lists(
            vec![
                record(json!({ "id": "a", "name": "A", "threadId": "a2", "tasks": [
                    { "threadId": "a1", "title": "First" }, { "threadId": "a2", "title": "Second" }] })),
                record(json!({ "id": "b", "name": "B", "threadId": "b-main" })),
            ],
            vec![
                record(
                    json!({ "id": "g", "name": "Room", "threadId": "g1", "tasks": [{ "threadId": "g1", "title": "Topic" }] }),
                ),
                record(
                    json!({ "id": "d", "name": "Direct", "dm": true, "threadId": "d1", "tasks": [{ "threadId": "d1", "title": "x" }] }),
                ),
            ],
        )
    }

    #[test]
    fn a_thread_belongs_to_the_bot_or_room_that_lists_it() {
        let registry = registry();
        let a = registry.bot_by_thread("a1").expect("bot a");
        assert_eq!(a["name"], "A");
        assert_eq!(
            registry.task_by_thread(a, "a1").expect("task")["title"],
            "First"
        );
        // A bot's current thread is its own even with no thread record for it.
        let b = registry.bot_by_thread("b-main").expect("bot b");
        assert!(registry.task_by_thread(b, "b-main").is_none());
        assert!(registry.bot_by_thread("g1").is_none());
        let room = registry.group_by_thread("g1").expect("room");
        assert_eq!(
            registry.group_task_by_thread(room, "g1").expect("topic")["title"],
            "Topic"
        );
        let direct = registry.group_by_thread("d1").expect("direct");
        assert!(registry.group_task_by_thread(direct, "d1").is_none());
        assert!(registry.has_thread("d1"));
        assert!(!registry.has_thread("nope"));
    }

    #[test]
    fn a_missing_bots_file_is_an_error_and_a_missing_groups_file_is_no_rooms() {
        let dir = std::env::temp_dir().join(format!("orb-registry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(Registry::load(&dir).is_err());
        std::fs::write(
            dir.join("bots.json"),
            r#"[{"id":"a","name":"A","threadId":"t"}]"#,
        )
        .unwrap();
        let loaded = Registry::load(&dir).unwrap();
        assert_eq!(loaded.bots().len(), 1);
        assert!(loaded.groups().is_empty());

        let mut reader = RegistryReader::new(&dir);
        assert!(reader.current().unwrap().has_thread("t"));
        // The original saves by renaming a new file into place.
        std::fs::write(
            dir.join("bots.json.tmp"),
            r#"[{"id":"a","name":"A","threadId":"t2"}]"#,
        )
        .unwrap();
        std::fs::rename(dir.join("bots.json.tmp"), dir.join("bots.json")).unwrap();
        assert!(reader.current().unwrap().has_thread("t2"));
        assert!(!reader.current().unwrap().has_thread("t"));
        std::fs::write(dir.join("bots.json"), "{").unwrap();
        assert!(reader.current().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
