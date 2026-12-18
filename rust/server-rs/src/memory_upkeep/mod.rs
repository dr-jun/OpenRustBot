//! Memory upkeep: what the original does to a bot's memory in the background
//! (`server/memory-upkeep.ts` of OpenMausBot v0.1.177 and the helpers it needs).
//!
//! Nothing here is wired: no route, turn or timer calls this module yet. Every function is compared
//! with the original's own answers (`scripts/record-upkeep.mjs` ->
//! `tests/data/upkeep-cases.json`, replayed by `tests.rs`).
//!
//! # What runs when
//!
//! ```text
//! start     takes memory-capture-pending.json (reads it, removes it) and asks its host for each
//!           saved turn of a bot that still keeps memory        [state::take_pending]
//!           NOT ported: putting those turns back into the buffer; the two timers
//!           (first tick after 60 s, then every 10 min)
//! a turn    noteTurn buffers the turn per bot and thread; a thread flushes after `quietMs`
//!           without a turn (default 2 min), at 6 turns, or with a sibling thread of the same bot
//!           due within 15 s; an exchange under 24 bytes on both sides is dropped
//!           NOT ported: the buffer and its timers (`CaptureBuffer`)   [capture::worth_capturing]
//! capture   one model call per bot for its flushed threads, at most 12 turns and 24,000 bytes
//!           a call; the rest wait                        [run::take_call, Upkeep::work/capture]
//!             reads  MEMORY.md, the topic index, profile-learned.json (what to forget)
//!             asks   capture::capture_prompt -> capture::parse_candidates (60 s)
//!             writes MEMORY.md (append), memory/<topic>.md, memory/archive.md when MEMORY.md
//!                    is over budget, a journal row per changed file (actor "upkeep", via
//!                    "capture", with the thread), the person's About me through the host
//!             then   organize (below); records lastCapture
//! organize  moves detail about one subject out of MEMORY.md     [Upkeep::organize, private]
//!             asks   organize::organize_prompt -> organize::parse_moves (60 s), 60 entries shown,
//!                    20 moved a call; never a health fact, a rule the person gave, or an entry
//!                    judged core before
//!             writes memory/<topic>.md first, MEMORY.md only for entries found in the topic
//!                    file afterwards; journal via "organize"; records core (newest 500)
//! tidy      on a tick, once a local day from the tidy hour on (default 3), for a bot that is on
//!           and not in a turn; or on request                    [Upkeep::tidy, Upkeep::due]
//!             pure   expired entries (until < today, compared as text) go to the archive,
//!                    duplicates (same fact_identity) lose all but the newest
//!             asks   tidy::contradiction_prompt -> tidy::parse_contradictions (60 s) from 5
//!                    live entries on, 200 shown; at most 20% of the live entries are struck a
//!                    run (at least one in a topic file)
//!             then   each topic file but the archive, in name order after the saved cursor:
//!                    the same, with at most 4 model checks and 60 s of wall clock a run
//!             writes memory/archive.md before MEMORY.md / the topic file; journal via "tidy";
//!                    records lastTidy and topicCursor
//! dream     on a tick after the tidy, for the one dreamer, once a local day, when at least 2
//!           chats came since the last dream that answered (the first looks back 7 days)
//!                                                               [Upkeep::dream, dream_due]
//!             asks   dream::dream_prompt -> dream::parse_dream (180 s), up to 20 chats
//!             checks dream::check_dream_facts: quoted from the person, no secret, every
//!                    number, path and address in the quotes
//!             writes MEMORY.md (supersede, append), topic files; journal via "dream";
//!                    records lastDream and dreamedTo; ideas are offered for 24 h
//! stop      answers queued callers "kept for the next start", saves what still waits to
//!           memory-capture-pending.json, writes the state           [Upkeep::stop]
//! forgetBot drops the bot from the queue, the pending file and the state  [Upkeep::forget_bot]
//! ```
//!
//! A step that was overtaken writes nothing more: after every model call it asks its host
//! whether upkeep was stopped (`generation`) or paused, whether the bot still keeps memory, and
//! re-reads the file the model was shown; when the file changed, the model's line numbers are
//! dropped. While a turn of the bot runs (`busy`) a tick skips it. While paused (a backup), a
//! capture whose call already answered goes back to the front of the queue.
//!
//! # The two JSON files
//!
//! See [`state`]: `memory-upkeep.json` (written when the batch that recorded something ends:
//! after a capture call, a requested tidy or dream, a whole tick; and at stop) and
//! `memory-capture-pending.json`.
//!
//! # Not ported, by design of this package
//!
//! - The model call itself and its timeout ([`run::UpkeepHost::ask`] is where it goes), the two
//!   timers, `CaptureBuffer`, the promise bookkeeping (`idle`, one tidy or dream in flight per
//!   bot), and `deps.writing` (a wrapper only a lending Cloud sets).
//! - `readMemoryOnlyFromRegularFiles` (a Cloud home's refusal of linked memory files).
//! - ICU collation of topic names outside printable ASCII ([`text::locale_compare`]); V8's
//!   `Date.parse` for a saved time that is text, and dates beyond the year 9999 (`run`); JSON
//!   nested deeper than 1,000 levels and escaped lone surrogates ([`json`]); the text of an
//!   operating-system error in a log line.

pub mod capture;
pub mod dream;
pub mod entries;
pub mod files;
pub mod json;
pub mod organize;
pub mod run;
pub mod runtime;
pub mod state;
pub mod text;
pub mod tidy;
pub mod topics;

#[cfg(test)]
mod tests;
