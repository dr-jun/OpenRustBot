//! A conversation's messages one page at a time, the page around one message, and its active path
//! (`server/thread-history.ts`, `server/thread-cache.ts` `load`, `Store.messagesTail`,
//! `Store.activePath`).
//!
//! The original answers from a transcript it holds in memory when it has one and from `messages.db`
//! when it has none; both give the same page. This port follows the second: every write reaches
//! `messages.db` before the original's memory changes (`appendMessage`, `patchMessage`), so the file
//! is never behind.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::db::MessageDb;
use crate::error::StorageError;
use crate::message::Message;

/// `MESSAGE_PAGE_MAX`.
pub const MESSAGE_PAGE_MAX: f64 = 200.0;
/// `DEFAULT_PAGE` (`server/index.ts`).
pub const DEFAULT_PAGE: usize = 50;

/// `pageSize(raw)`: a page size from a query string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageSize {
    /// The parameter is not there.
    Absent,
    /// It is there and is not a non-negative whole number: the caller answers 400.
    Invalid,
    Size(usize),
}

pub fn page_size(raw: Option<&str>) -> PageSize {
    let Some(raw) = raw else {
        return PageSize::Absent;
    };
    let size = crate::js::js_number(raw);
    // `!Number.isInteger(size) || size < 0`; `-0` is an integer and not below zero.
    if !size.is_finite() || size.fract() != 0.0 || size < 0.0 {
        return PageSize::Invalid;
    }
    PageSize::Size(size.min(MESSAGE_PAGE_MAX) as usize)
}

/// A conversation as the original holds it in memory: every row, oldest first, rows stored without a
/// parent chained onto the row before them.
pub struct ThreadState {
    pub messages: Vec<Message>,
    pub active_leaf_id: Option<String>,
}

/// `{ messages, hasMore, activeLeafId }`.
#[derive(Debug, Serialize)]
pub struct HistoryPage {
    pub messages: Vec<Message>,
    #[serde(rename = "hasMore")]
    pub has_more: bool,
    #[serde(rename = "activeLeafId")]
    pub active_leaf_id: Option<String>,
}

impl HistoryPage {
    /// `{ ...page, messages: page.messages.map(pageMessage) }`.
    pub fn into_wire(self) -> Result<Self, StorageError> {
        Ok(Self {
            messages: self
                .messages
                .into_iter()
                .map(Message::into_page)
                .collect::<Result<_, _>>()?,
            ..self
        })
    }
}

/// Reads conversations from a `messages.db`; `data_dir` is where a transcript file from before
/// `messages.db` would lie.
pub struct History<'a> {
    db: &'a MessageDb,
    data_dir: PathBuf,
}

impl<'a> History<'a> {
    pub fn new(db: &'a MessageDb, data_dir: impl AsRef<Path>) -> Self {
        Self {
            db,
            data_dir: data_dir.as_ref().to_path_buf(),
        }
    }

    /// A conversation with no rows may be one kept in `messages-<threadId>.json` from before
    /// `messages.db`, which the original imports on its first read. Importing is a write, and it is the
    /// owner's to make.
    fn empty_thread(&self, thread_id: &str) -> Result<ThreadState, StorageError> {
        if self
            .data_dir
            .join(format!("messages-{thread_id}.json"))
            .exists()
        {
            return Err(StorageError::unsupported(
                "this conversation is still in a transcript file from before messages.db",
            ));
        }
        Ok(ThreadState {
            messages: Vec::new(),
            active_leaf_id: None,
        })
    }

    /// `ThreadCache.load(threadId, rows)`.
    fn load(mut messages: Vec<Message>, stored_leaf: Option<String>) -> ThreadState {
        let mut previous: Option<String> = None;
        for message in &mut messages {
            message.chain_onto(previous.as_deref());
            previous = Some(message.id().to_string());
        }
        // `rows.activeLeafId || (messages.at(-1)?.id ?? null)`
        let active_leaf_id = stored_leaf.filter(|leaf| !leaf.is_empty()).or(previous);
        ThreadState {
            messages,
            active_leaf_id,
        }
    }

    /// `Store.thread(threadId)` without the cache: `load(readThread(threadId))`.
    pub fn thread(&self, thread_id: &str) -> Result<ThreadState, StorageError> {
        let rows = self.db.thread_rows(thread_id)?;
        if rows.is_empty() {
            return self.empty_thread(thread_id);
        }
        Ok(Self::load(rows, self.db.stored_active_leaf(thread_id)?))
    }

    /// `readStoredActiveLeaf(threadId) || lastMessageId(threadId)`.
    fn leaf_or_last(&self, thread_id: &str) -> Result<Option<String>, StorageError> {
        match self
            .db
            .stored_active_leaf(thread_id)?
            .filter(|leaf| !leaf.is_empty())
        {
            Some(leaf) => Ok(Some(leaf)),
            None => self.db.last_message_id(thread_id),
        }
    }

    /// `Store.messagesTail(threadId, limit)`: the newest `limit` messages.
    pub fn tail(&self, thread_id: &str, limit: usize) -> Result<HistoryPage, StorageError> {
        // readThreadTail + decodeMessagePage
        let mut rows = self.db.newest_rows(thread_id, limit as i64 + 1)?;
        let state = if rows.is_empty() {
            self.empty_thread(thread_id)?
        } else {
            let has_more = rows.len() > limit;
            rows.truncate(limit);
            rows.reverse();
            let legacy_rows = rows.iter().any(Message::lacks_parent_id);
            if has_more && !legacy_rows {
                let active_leaf_id = match self
                    .db
                    .stored_active_leaf(thread_id)?
                    .filter(|leaf| !leaf.is_empty())
                {
                    Some(leaf) => Some(leaf),
                    None => match rows.last() {
                        Some(last) => Some(last.id().to_string()),
                        None => self.db.last_message_id(thread_id)?,
                    },
                };
                return Ok(HistoryPage {
                    messages: rows,
                    has_more: true,
                    active_leaf_id,
                });
            }
            // Legacy rows chain only on a full load.
            let rows = if legacy_rows {
                self.db.thread_rows(thread_id)?
            } else {
                rows
            };
            Self::load(rows, self.db.stored_active_leaf(thread_id)?)
        };
        let ThreadState {
            mut messages,
            active_leaf_id,
        } = state;
        let start = messages.len().saturating_sub(limit);
        Ok(HistoryPage {
            messages: messages.split_off(start),
            has_more: start > 0,
            active_leaf_id,
        })
    }

    /// `messagesBefore`: the `limit` messages before `before`, or `None` when the conversation has no
    /// such message (the route answers 404, never the newest page).
    pub fn before(
        &self,
        thread_id: &str,
        before: &str,
        limit: usize,
    ) -> Result<Option<HistoryPage>, StorageError> {
        let Some(cursor) = self.db.message_rowid(thread_id, before)? else {
            if self.db.last_message_id(thread_id)?.is_some() {
                return Ok(None);
            }
            return Ok(slice_before(self.thread(thread_id)?, before, limit));
        };
        let mut rows = self.db.earlier_rows(thread_id, cursor, limit as i64 + 1)?;
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        rows.reverse();
        if rows.iter().any(Message::lacks_parent_id) {
            return Ok(slice_before(self.thread(thread_id)?, before, limit));
        }
        Ok(Some(HistoryPage {
            messages: rows,
            has_more,
            active_leaf_id: self.leaf_or_last(thread_id)?,
        }))
    }

    /// `messagesAround`: the page of `limit` messages with `message_id` in its middle, pushed back from
    /// either end of the conversation.
    pub fn around(
        &self,
        thread_id: &str,
        message_id: &str,
        limit: usize,
    ) -> Result<Option<HistoryPage>, StorageError> {
        if limit < 1 {
            return Ok(slice_around(self.thread(thread_id)?, message_id, limit));
        }
        let Some(cursor) = self.db.message_rowid(thread_id, message_id)? else {
            if self.db.last_message_id(thread_id)?.is_some() {
                return Ok(None);
            }
            return Ok(slice_around(self.thread(thread_id)?, message_id, limit));
        };
        let mut earlier = self.db.earlier_rows(thread_id, cursor, limit as i64 + 1)?;
        let earlier_has_more = earlier.len() > limit;
        earlier.truncate(limit);
        earlier.reverse();
        let later = self.db.later_rows(thread_id, cursor, limit as i64)?;
        let mut near = earlier;
        near.extend(later);
        if near.iter().any(Message::lacks_parent_id) {
            return Ok(slice_around(self.thread(thread_id)?, message_id, limit));
        }
        let state = ThreadState {
            messages: near,
            active_leaf_id: self.leaf_or_last(thread_id)?,
        };
        Ok(
            slice_around(state, message_id, limit).map(|page| HistoryPage {
                has_more: page.has_more || earlier_has_more,
                ..page
            }),
        )
    }

    /// The ids of `Store.activePath(threadId)`: from the active leaf up through each parent.
    pub fn active_path_ids(&self, thread_id: &str) -> Result<HashSet<String>, StorageError> {
        let state = self.thread(thread_id)?;
        let parents: HashMap<&str, Option<&str>> = state
            .messages
            .iter()
            .map(|message| (message.id(), message.parent_id()))
            .collect();
        let mut path = HashSet::new();
        let mut current = state
            .active_leaf_id
            .as_deref()
            .filter(|leaf| !leaf.is_empty());
        while let Some(id) = current {
            let Some(parent) = parents.get(id) else {
                break;
            };
            // A parent chain that loops would never end in the original; stop where it closes.
            if !path.insert(id.to_string()) {
                break;
            }
            current = *parent;
        }
        Ok(path)
    }
}

/// `sliceBefore`.
fn slice_before(state: ThreadState, before: &str, limit: usize) -> Option<HistoryPage> {
    let ThreadState {
        mut messages,
        active_leaf_id,
    } = state;
    let end = messages.iter().position(|message| message.id() == before)?;
    let start = end.saturating_sub(limit);
    messages.truncate(end);
    Some(HistoryPage {
        messages: messages.split_off(start),
        has_more: start > 0,
        active_leaf_id,
    })
}

/// `sliceAround`.
fn slice_around(state: ThreadState, message_id: &str, limit: usize) -> Option<HistoryPage> {
    let ThreadState {
        mut messages,
        active_leaf_id,
    } = state;
    let index = messages
        .iter()
        .position(|message| message.id() == message_id)? as i64;
    let (limit, length) = (limit as i64, messages.len() as i64);
    // `Math.floor((limit - 1) / 2)` rounds toward negative infinity: -1 for a limit of 0.
    let before = (limit - 1).div_euclid(2);
    let start = (index - before).min(length - limit).max(0);
    let stop = length.min(start + limit);
    messages.truncate(stop as usize);
    Some(HistoryPage {
        messages: messages.split_off(start as usize),
        has_more: start > 0,
        active_leaf_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_size_reads_a_query_value_as_the_original_does() {
        assert_eq!(page_size(None), PageSize::Absent);
        assert_eq!(page_size(Some("")), PageSize::Size(0));
        assert_eq!(page_size(Some("0")), PageSize::Size(0));
        assert_eq!(page_size(Some("-0")), PageSize::Size(0));
        assert_eq!(page_size(Some("1")), PageSize::Size(1));
        assert_eq!(page_size(Some(" 7 ")), PageSize::Size(7));
        assert_eq!(page_size(Some("1e2")), PageSize::Size(100));
        assert_eq!(page_size(Some("0x10")), PageSize::Size(16));
        assert_eq!(page_size(Some("200")), PageSize::Size(200));
        assert_eq!(page_size(Some("201")), PageSize::Size(200));
        assert_eq!(page_size(Some("1e300")), PageSize::Size(200));
        assert_eq!(page_size(Some("-1")), PageSize::Invalid);
        assert_eq!(page_size(Some("1.5")), PageSize::Invalid);
        assert_eq!(page_size(Some("abc")), PageSize::Invalid);
        assert_eq!(page_size(Some("Infinity")), PageSize::Invalid);
        assert_eq!(page_size(Some("NaN")), PageSize::Invalid);
    }
}
