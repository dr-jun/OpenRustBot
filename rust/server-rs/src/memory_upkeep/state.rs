//! The two JSON files upkeep keeps in the data directory (`server/memory-upkeep.ts:103-207`).
//!
//! `memory-upkeep.json` — what each bot's last tidy, capture and dream reported, written as
//! `JSON.stringify(state, null, 2)` and a newline, mode `0600`, by an atomic write:
//!
//! ```text
//! { "bots": { "<botId>": {
//!     "lastTidy":    { at, expired, duplicates, superseded, deferred, organized?,
//!                      contradictionsChecked, topicChecks?, topicsDeferred?, note? },
//!     "lastCapture": { at, added, topics, aboutMe, organized?, note? },
//!     "core":        [ identity of each fact organize judged core, the newest 500 ],
//!     "topicCursor": "<name of the last topic file a tidy checked with the model>",
//!     "lastDream":   { at, conversations, learned: [{text, where}], outdated: [{was, now}],
//!                      ideas: [text], aboutMe, note? },
//!     "dreamedTo":   <at of the last dream whose model call answered>
//! } } }
//! ```
//!
//! The file is read once and kept as parsed, so a key this code does not know is written back
//! unchanged. A key of one bot keeps the place it first took; a patch adds new keys at the end.
//!
//! `memory-capture-pending.json` — the conversations still waiting for their capture call at
//! shutdown, as `JSON.stringify` on one line and a newline, mode `0600`:
//! `{"batches":[{"botId","threadId","turnIds":[...]}]}`, at most 50 threads of 6 turn ids each.
//! Written by `stop`, read and removed by `start` (removed before it is replayed, so a start that
//! fails part way never replays it twice), and cut by `forgetBot`.

use std::path::{Path, PathBuf};

use super::capture::CaptureBatch;
use super::json::{Js, array_index, parse};
use crate::store::write_atomic;

pub const MAX_PENDING_THREADS: usize = 50;
pub const CAPTURE_MAX_TURNS: usize = 6;
pub const MAX_CORE: usize = 500;

fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("memory-upkeep.json")
}

fn pending_path(data_dir: &Path) -> PathBuf {
    data_dir.join("memory-capture-pending.json")
}

fn read_utf8(path: &Path) -> Option<String> {
    Some(String::from_utf8_lossy(&std::fs::read(path).ok()?).into_owned())
}

/// `mkdirSync(DATA_DIR, { recursive: true, mode: 0o700 })` and an atomic write, mode `0600`.
fn write_private(data_dir: &Path, path: &Path, text: &str) -> bool {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(data_dir).is_ok() && write_atomic(path, text).is_ok()
}

/// `UpkeepState`: the parsed file. `bots` is whatever the file held under that key, an object or
/// (from a hand-edited file) a list; a list's named properties live in `named`, as JavaScript
/// keeps them in memory and leaves them out of the file.
#[derive(Debug, Clone, PartialEq)]
pub struct UpkeepState {
    root: Vec<(String, Js)>,
    named: Vec<(String, Js)>,
}

impl Default for UpkeepState {
    fn default() -> Self {
        Self {
            root: vec![("bots".to_owned(), Js::Obj(Vec::new()))],
            named: Vec::new(),
        }
    }
}

/// `{ ...value }`: the own properties a spread copies.
fn spread(value: Option<&Js>) -> Vec<(String, Js)> {
    match value {
        Some(Js::Obj(entries)) => entries.clone(),
        Some(Js::Arr(items)) => items
            .iter()
            .enumerate()
            .filter(|(_, item)| !matches!(item, Js::Undefined))
            .map(|(index, item)| (index.to_string(), item.clone()))
            .collect(),
        Some(Js::Str(text)) => text
            .encode_utf16()
            .enumerate()
            .map(|(index, unit)| {
                (
                    index.to_string(),
                    Js::Str(String::from_utf16_lossy(&[unit])),
                )
            })
            .collect(),
        _ => Vec::new(),
    }
}

impl UpkeepState {
    /// `loadState` on the file's text: anything that does not parse to an object with an object
    /// (or list) under `bots` starts empty.
    pub fn from_text(text: Option<&str>) -> Self {
        match text.and_then(parse) {
            Some(Js::Obj(root))
                if root
                    .iter()
                    .any(|(key, value)| key == "bots" && value.is_object_like()) =>
            {
                Self {
                    root,
                    named: Vec::new(),
                }
            }
            _ => Self::default(),
        }
    }

    /// `loadState` (`server/memory-upkeep.ts:121-128`).
    pub fn load(data_dir: &Path) -> Self {
        Self::from_text(read_utf8(&state_path(data_dir)).as_deref())
    }

    /// The file's text: `JSON.stringify(state, null, 2)` and a newline.
    pub fn to_text(&self) -> String {
        format!("{}\n", Js::Obj(self.root.clone()).stringify(true))
    }

    /// `saveState` (`server/memory-upkeep.ts:131-139`): whether the file on disk is now current.
    pub fn save(&self, data_dir: &Path) -> bool {
        write_private(data_dir, &state_path(data_dir), &self.to_text())
    }

    fn bots(&self) -> &Js {
        self.root
            .iter()
            .find(|(key, _)| key == "bots")
            .map_or(&Js::Null, |(_, value)| value)
    }

    fn bots_mut(&mut self) -> Option<&mut Js> {
        self.root
            .iter_mut()
            .find(|(key, _)| key == "bots")
            .map(|(_, value)| value)
    }

    /// `state.bots[botId]`; `None` is `undefined`.
    pub fn bot(&self, bot_id: &str) -> Option<&Js> {
        let found = match self.bots() {
            Js::Obj(_) => self.bots().get(bot_id),
            Js::Arr(items) => match array_index(bot_id) {
                Some(index) => items.get(index as usize),
                None => self
                    .named
                    .iter()
                    .find(|(key, _)| key == bot_id)
                    .map(|(_, v)| v),
            },
            _ => None,
        };
        found.filter(|value| !matches!(value, Js::Undefined))
    }

    /// `state.bots[botId]?.[key]`: a property of the bot's record when that record is an object.
    pub fn bot_value(&self, bot_id: &str, key: &str) -> Option<&Js> {
        self.bot(bot_id).and_then(|bot| bot.get(key))
    }

    fn set_bot(&mut self, bot_id: &str, value: Js) {
        let index = array_index(bot_id);
        match (self.bots_mut(), index) {
            (Some(Js::Obj(entries)), _) => {
                match entries.iter_mut().find(|(key, _)| key == bot_id) {
                    Some(slot) => slot.1 = value,
                    None => entries.push((bot_id.to_owned(), value)),
                }
            }
            (Some(Js::Arr(items)), Some(index)) => {
                let index = index as usize;
                if items.len() <= index {
                    items.resize(index + 1, Js::Undefined);
                }
                items[index] = value;
            }
            (Some(Js::Arr(_)), None) => {
                match self.named.iter_mut().find(|(key, _)| key == bot_id) {
                    Some(slot) => slot.1 = value,
                    None => self.named.push((bot_id.to_owned(), value)),
                }
            }
            _ => {}
        }
    }

    /// `state.bots[botId] = { ...state.bots[botId], ...patch }`. A patch value of
    /// [`Js::Undefined`] takes the key's place and reads as absent.
    pub fn patch_bot(&mut self, bot_id: &str, patch: Vec<(String, Js)>) {
        let mut record = spread(self.bot(bot_id));
        for (key, value) in patch {
            match record.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = value,
                None => record.push((key, value)),
            }
        }
        self.set_bot(bot_id, Js::Obj(record));
    }

    /// `if (!state.bots[botId]) return; delete state.bots[botId]`: whether anything was removed.
    /// A record that is falsy (`null`, `0`, `""`, `false`) stays, as in the original.
    pub fn forget_bot(&mut self, bot_id: &str) -> bool {
        if !self.bot(bot_id).is_some_and(Js::truthy) {
            return false;
        }
        let index = array_index(bot_id);
        match (self.bots_mut(), index) {
            (Some(Js::Obj(entries)), _) => entries.retain(|(key, _)| key != bot_id),
            (Some(Js::Arr(items)), Some(index)) => items[index as usize] = Js::Undefined,
            (Some(Js::Arr(_)), None) => self.named.retain(|(key, _)| key != bot_id),
            _ => {}
        }
        true
    }
}

/// One thread's saved turns in `memory-capture-pending.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingBatch {
    pub bot_id: String,
    pub thread_id: String,
    pub turn_ids: Vec<String>,
}

fn last<T>(mut items: Vec<T>, max: usize) -> Vec<T> {
    let extra = items.len().saturating_sub(max);
    items.drain(..extra);
    items
}

/// What `savePending` would write for these waiting batches: `None` when no batch has a turn id.
/// Batches of one bot and thread are joined; each keeps its newest six turn ids, the file its
/// newest fifty threads.
pub fn pending_text(batches: &[CaptureBatch]) -> Option<String> {
    let mut by_thread: Vec<PendingBatch> = Vec::new();
    for batch in batches {
        let ids: Vec<&String> = batch
            .turns
            .iter()
            .filter_map(|turn| turn.turn_id.as_ref())
            .filter(|id| !id.is_empty())
            .collect();
        if ids.is_empty() {
            continue;
        }
        let at = match by_thread
            .iter()
            .position(|entry| entry.bot_id == batch.bot_id && entry.thread_id == batch.thread_id)
        {
            Some(at) => at,
            None => {
                by_thread.push(PendingBatch {
                    bot_id: batch.bot_id.clone(),
                    thread_id: batch.thread_id.clone(),
                    turn_ids: Vec::new(),
                });
                by_thread.len() - 1
            }
        };
        // Checked against the ids already kept, not against each other: a batch that names one
        // turn twice keeps it twice, as in the original.
        let fresh: Vec<String> = ids
            .into_iter()
            .filter(|id| !by_thread[at].turn_ids.contains(id))
            .cloned()
            .collect();
        by_thread[at].turn_ids.extend(fresh);
    }
    if by_thread.is_empty() {
        return None;
    }
    let batches: Vec<Js> = last(by_thread, MAX_PENDING_THREADS)
        .into_iter()
        .map(|entry| {
            Js::object([
                ("botId", Js::Str(entry.bot_id)),
                ("threadId", Js::Str(entry.thread_id)),
                (
                    "turnIds",
                    Js::Arr(
                        last(entry.turn_ids, CAPTURE_MAX_TURNS)
                            .into_iter()
                            .map(Js::Str)
                            .collect(),
                    ),
                ),
            ])
        })
        .collect();
    Some(format!(
        "{}\n",
        Js::object([("batches", Js::Arr(batches))]).stringify(false)
    ))
}

/// `savePending` (`server/memory-upkeep.ts:149-168`). A failed write is not an error.
pub fn save_pending(data_dir: &Path, batches: &[CaptureBatch]) {
    if let Some(text) = pending_text(batches) {
        write_private(data_dir, &pending_path(data_dir), &text);
    }
}

/// `takePending` (`server/memory-upkeep.ts:171-189`): reads the file and removes it, then gives
/// the batches that are well formed (a file that is a link is read through and the link removed).
pub fn take_pending(data_dir: &Path) -> Vec<PendingBatch> {
    let path = pending_path(data_dir);
    let Some(raw) = read_utf8(&path) else {
        return Vec::new();
    };
    let _ = std::fs::remove_file(&path);
    let Some(parsed) = parse(&raw) else {
        return Vec::new();
    };
    let Some(batches) = parsed.get("batches").and_then(Js::as_array) else {
        return Vec::new();
    };
    let valid: Vec<PendingBatch> = batches
        .iter()
        .filter_map(|batch| {
            Some(PendingBatch {
                bot_id: batch.get("botId")?.as_str()?.to_owned(),
                thread_id: batch.get("threadId")?.as_str()?.to_owned(),
                turn_ids: batch
                    .get("turnIds")?
                    .as_array()?
                    .iter()
                    .filter_map(Js::as_str)
                    .map(str::to_owned)
                    .collect(),
            })
        })
        .collect();
    last(valid, MAX_PENDING_THREADS)
        .into_iter()
        .map(|batch| PendingBatch {
            turn_ids: last(batch.turn_ids, CAPTURE_MAX_TURNS),
            ..batch
        })
        .collect()
}

/// `dropPending` (`server/memory-upkeep.ts:191-207`): a deleted bot's saved turns leave the file;
/// the file goes when nothing is left. What stays is written back as it was parsed.
pub fn drop_pending(data_dir: &Path, bot_id: &str) {
    let path = pending_path(data_dir);
    let Some(parsed) = read_utf8(&path).as_deref().and_then(parse) else {
        return;
    };
    let Some(batches) = parsed.get("batches").and_then(Js::as_array) else {
        return;
    };
    let kept: Vec<Js> = batches
        .iter()
        .filter(|batch| batch.get("botId").and_then(Js::as_str) != Some(bot_id))
        .cloned()
        .collect();
    if kept.len() == batches.len() {
        return;
    }
    if kept.is_empty() {
        let _ = std::fs::remove_file(&path);
    } else {
        let text = format!(
            "{}\n",
            Js::object([("batches", Js::Arr(kept))]).stringify(false)
        );
        let _ = write_atomic(&path, &text);
    }
}
