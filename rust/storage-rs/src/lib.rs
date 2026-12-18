//! Storage and search for OpenRustBot, in the on-disk formats of OpenMausBot v0.1.177 (`f02fb41`,
//! Profile A): `messages.db` (SQLite WAL, FTS5 recall index) and the `bots.json` / `groups.json`
//! registries. A data directory written by the original is read here unchanged, and a `messages.db`
//! created here has the schema the original creates.
//!
//! - [`db`]: `messages.db`, schema and rows (`server/message-db.ts`).
//! - [`history`]: conversation pages and the active path (`server/thread-history.ts`).
//! - [`message`]: one message and its page form (`server/host/message-pages.ts`).
//! - [`registry`]: which bot or room has which thread (`server/registry-store.ts`, read side).
//! - [`search`]: message search and `GET /api/search` hits (`server/message-search-query.ts`).
//! - [`cjk`]: the CJK form of the recall index (`server/cjk-search.ts`).
//! - [`bulk_delete`]: the body of a bulk thread deletion (`server/routes/bulk-delete.ts`).
//! - [`js`]: the JavaScript string and number rules those answers depend on.
//!
//! Features: `F04` search, `F08` threads and branches, `F16` recall index, `F45` bulk delete.

#![forbid(unsafe_code)]

/// The SQLite binding this crate opens its databases with, for readers of the original's other
/// databases (`bursts.db`).
pub use rusqlite;

pub mod bulk_delete;
pub mod cjk;
pub mod db;
pub mod error;
pub mod history;
pub mod js;
pub mod message;
pub mod recall;
pub mod registry;
pub mod search;

pub use error::StorageError;
