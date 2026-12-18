//! Who opened each conversation (`server/thread-starters.ts`): `thread-starters.json` in the data
//! directory, written atomically with mode `0o600` whenever a paired session creates or forks a
//! thread (`server/routes/tasks.ts:180, 219`).
//!
//! Write-once per thread, capped at `50_000` entries (oldest insertion evicted first), and never
//! deleted when a thread or bot is removed.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::js::Obj;

/// `MAX_ENTRIES` (`server/thread-starters.ts:10`).
const MAX_ENTRIES: usize = 50_000;

/// `KEY = /^p_[\w-]{22}$/` (`server/thread-starters.ts:8`).
fn is_valid_person_key(person: &str) -> bool {
    let bytes = person.as_bytes();
    bytes.len() == 24
        && bytes.starts_with(b"p_")
        && bytes[2..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

/// `THREAD = /^[\w-]{1,128}$/` (`server/thread-starters.ts:9`).
fn is_valid_thread_id(thread_id: &str) -> bool {
    let bytes = thread_id.as_bytes();
    (1..=128).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

/// Persistent map of `threadId -> personKey` stored in `<dataDir>/thread-starters.json`.
#[derive(Debug)]
pub struct ThreadStarters {
    file: PathBuf,
    starters: Obj,
}

impl ThreadStarters {
    /// Opens `<file>` if present and imports every valid `(threadId, personKey)` entry in order.
    /// Does not create the file on disk until [`Self::set`] records an entry.
    pub fn open(file: PathBuf) -> Self {
        let mut starters = Obj::new();
        match std::fs::read_to_string(&file) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(parsed)) => {
                    for (thread_id, value) in parsed {
                        if is_valid_thread_id(&thread_id)
                            && let Some(person) = value.as_str()
                            && is_valid_person_key(person)
                        {
                            starters.insert(thread_id, Value::String(person.to_owned()));
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    eprintln!(
                        "thread starters: could not read {}: {error}",
                        file.display()
                    );
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                eprintln!(
                    "thread starters: could not read {}: {error}",
                    file.display()
                );
            }
        }
        Self { file, starters }
    }

    /// `get(threadId)` (`server/thread-starters.ts:30-32`).
    pub fn get(&self, thread_id: &str) -> Option<&str> {
        self.starters.get(thread_id).and_then(Value::as_str)
    }

    /// `set(threadId, person)` (`server/thread-starters.ts:35-44`): write-once per thread,
    /// evicts oldest entries past `MAX_ENTRIES`, and saves atomically with mode `0o600`.
    pub fn set(&mut self, thread_id: &str, person: &str) {
        self.set_with_limit(thread_id, person, MAX_ENTRIES);
    }

    fn set_with_limit(&mut self, thread_id: &str, person: &str, limit: usize) {
        if !is_valid_person_key(person)
            || !is_valid_thread_id(thread_id)
            || self.starters.contains_key(thread_id)
        {
            return;
        }
        self.starters
            .insert(thread_id.to_owned(), Value::String(person.to_owned()));
        while self.starters.len() > limit {
            let Some(oldest) = self.starters.keys().next().cloned() else {
                break;
            };
            self.starters.shift_remove(&oldest);
        }
        self.save();
    }

    fn save(&self) {
        if let Err(error) = write_starters_file(&self.file, &self.starters) {
            eprintln!(
                "thread starters: could not write {}: {error}",
                self.file.display()
            );
        }
    }
}

fn write_starters_file(file: &Path, starters: &Obj) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        let mut dir = std::fs::DirBuilder::new();
        dir.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.create(parent)?;
    }
    // Mirror `JSON.stringify(Object.fromEntries(this.starters)) + "\n"`: ECMAScript ordinary
    // object key order places array-index keys first in ascending numeric order, followed by
    // remaining string keys in insertion order.
    let mut ordered = Obj::with_capacity(starters.len());
    for key in auth_rs::js::object_keys(starters) {
        if let Some(value) = starters.get(key) {
            ordered.insert(key.to_owned(), value.clone());
        }
    }
    let body = format!(
        "{}\n",
        serde_json::to_string(&Value::Object(ordered)).map_err(std::io::Error::other)?
    );
    let tmp = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        file.display(),
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write_res = (|| -> std::io::Result<()> {
        let mut handle = options.open(&tmp)?;
        handle.write_all(body.as_bytes())?;
        handle.sync_all()?;
        drop(handle);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, file)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "orb-thread-starters-{tag}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("thread-starters.json");
        (dir, file)
    }

    #[test]
    fn validates_person_keys_and_thread_ids_like_original() {
        let valid_key = "p_0123456789abcdefABCDEF";
        assert!(is_valid_person_key(valid_key));
        assert!(!is_valid_person_key("p_short"));
        assert!(!is_valid_person_key("x_0123456789abcdefABCDEF"));
        assert!(!is_valid_person_key("p_0123456789abcdefABCDE!"));
        assert!(!is_valid_person_key("p_0123456789abcdefABCDEF0"));

        assert!(is_valid_thread_id("t-1_a"));
        assert!(is_valid_thread_id(&"a".repeat(128)));
        assert!(!is_valid_thread_id(""));
        assert!(!is_valid_thread_id(&"a".repeat(129)));
        assert!(!is_valid_thread_id("bad.id"));
    }

    #[test]
    fn loads_existing_writes_once_preserves_order_and_mode_600() {
        let (dir, file) = temp_file("basic");
        let p1 = auth_rs::person_key("s1", None);
        let p2 = auth_rs::person_key("s2", None);

        // Opening a missing file does not create it.
        let mut ts = ThreadStarters::open(file.clone());
        assert!(!file.exists());

        // Invalid inputs are ignored and do not create the file.
        ts.set("bad.thread", &p1);
        ts.set("thread-1", "not-a-person-key");
        assert!(!file.exists());

        // First set writes compact JSON + trailing newline with mode 0o600.
        ts.set("thread-1", &p1);
        assert_eq!(ts.get("thread-1"), Some(p1.as_str()));
        let raw = std::fs::read_to_string(&file).unwrap();
        assert_eq!(raw, format!(r#"{{"thread-1":"{p1}"}}"#) + "\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Write-once: setting an existing thread id again is ignored.
        ts.set("thread-1", &p2);
        assert_eq!(ts.get("thread-1"), Some(p1.as_str()));

        // Reopen preserves existing entries and skips invalid entries already on disk.
        std::fs::write(
            &file,
            format!(
                r#"{{"thread-1":"{p1}","bad.key":"{p2}","thread-bad-val":"nope","thread-2":"{p2}"}}"#
            ) + "\n",
        )
        .unwrap();
        let mut reopened = ThreadStarters::open(file.clone());
        assert_eq!(reopened.get("thread-1"), Some(p1.as_str()));
        assert_eq!(reopened.get("thread-2"), Some(p2.as_str()));
        assert_eq!(reopened.get("bad.key"), None);
        assert_eq!(reopened.get("thread-bad-val"), None);

        reopened.set("thread-3", &p1);
        let raw2 = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            raw2,
            format!(r#"{{"thread-1":"{p1}","thread-2":"{p2}","thread-3":"{p1}"}}"#) + "\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evicts_oldest_entries_past_limit_and_matches_js_key_order() {
        let (dir, file) = temp_file("evict");
        let p1 = auth_rs::person_key("s1", None);
        let mut ts = ThreadStarters::open(file.clone());
        ts.set_with_limit("t-first", &p1, 3);
        ts.set_with_limit("t-second", &p1, 3);
        ts.set_with_limit("10", &p1, 3);
        ts.set_with_limit("2", &p1, 3);
        assert_eq!(ts.get("t-first"), None);
        assert_eq!(ts.get("t-second"), Some(p1.as_str()));
        assert_eq!(ts.get("10"), Some(p1.as_str()));
        assert_eq!(ts.get("2"), Some(p1.as_str()));
        let raw = std::fs::read_to_string(&file).unwrap();
        // Array-index keys ("2", "10") sort numerically before non-index keys ("t-second").
        assert_eq!(
            raw,
            format!(r#"{{"2":"{p1}","10":"{p1}","t-second":"{p1}"}}"#) + "\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
