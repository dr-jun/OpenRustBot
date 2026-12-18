//! The per-turn workspace checkpoints of OpenMausBot v0.1.177 (f02fb41), `server/checkpoints.ts`,
//! with what it imports from `server/group-exec.ts` and `server/job-slots.ts`.
//!
//! A checkpoint is a commit in a shadow git repository kept per bot and folder under
//! `<data dir>/checkpoints/<bot id>/<16 hex of sha256(real path of the folder)>`. Every git call sets
//! `GIT_DIR` to the shadow and `GIT_WORK_TREE` to the folder and clears the inherited `GIT_`
//! namespace, so the user's own `.git` is never read, written or locked. The folder itself is only
//! read: v0.1.177 takes checkpoints and tells what changed since one (the turn digest's file list);
//! it has no restore, no fork of a thread's checkpoints and no cleanup of its own (a deleted bot's
//! shadows are removed by `server/host/delete-leftovers.ts` after [`Checkpoints::quiet`]).
//!
//! # What the server calls
//!
//! | Original | Here | Called at (`server/index.ts`) |
//! | --- | --- | --- |
//! | `refusalReason(cwd)` | [`refusal_reason`] | 5375 (given to the checkpoint seeds) |
//! | `snapshot(botId, cwd, label, signal, { pin })` | [`Checkpoints::snapshot`] | 8180 (before a turn's dispatch) |
//! | `diffWorkingTree(botId, cwd, fromHash, signal)` | [`Checkpoints::diff_working_tree`] | 5493 (the digest's files) |
//! | `release(botId, cwd, pin)` | [`Checkpoints::release`] | 5383, 5511, 8182 |
//! | `prime(botId, cwd, signal)` | [`Checkpoints::prime`] | 5375 (given to the checkpoint seeds) |
//! | `quiet(botId)` | [`Checkpoints::quiet`] | 11976 (before a deleted bot's shadows are removed) |
//! | `stopCollections()` | [`Checkpoints::stop_collections`] | 15207 (shutdown) |
//! | `CHECKPOINTS_DIR` | [`Checkpoints::checkpoints_dir`] | tests only |
//! | `GC_EVERY_COMMITS`, `FAILURES_BEFORE_OFF` | the constants of the same names | tests only |
//!
//! # The states of a bot's folder
//!
//! | State | How it is entered | What is on disk and in memory |
//! | --- | --- | --- |
//! | refused | [`refusal_reason`] is not `None` (home, Desktop, Documents, Downloads, the root, not a folder, not absolute) | nothing; every call returns its fallback |
//! | no shadow yet | first call for the bot and folder | nothing |
//! | being made | `makeShadow`: `git init` and the empty base commit in `<shadow>.<pid>.new`, then one rename | the draft folder (0700), its `gitconfig` and `gitconfig_empty` (0600) |
//! | initialised | the rename | `<shadow>/.git` with `HEAD` on `main` at the base commit |
//! | taken over | the shadow's first use in this process (`takeOver`): gitconfig rewritten, a running collection of a dead server outlasted, stale locks cleared, a locked index left for a copy (`omb-index`), leftover pins swept | `takenOver`, `locksCleared`, maybe `droppedPins` |
//! | snapshot taken | [`Checkpoints::snapshot`] returned a hash: HEAD is the base, or a commit whose only parent is the base | `snapshotIndex`; with a pin, `refs/omb-live/<16 hex of sha256(pin)>` and `heldPins` |
//! | unchanged | a snapshot of a folder whose tree equals HEAD's | HEAD stays; the hash returned is HEAD's |
//! | legacy history | HEAD has ancestors beyond the base | the next snapshot compacts it onto the root commit |
//! | primed | [`Checkpoints::prime`]: the folder is read into the index, no ref moves | the index |
//! | collection due | 25 changed snapshots, freed pins or history, 6 700 loose objects, 256 MiB of new data, or an owed collection | `pendingCollections` |
//! | collecting (pruned) | the turn's diff or release queues it: `git reflog expire`, `git gc --prune=<start>` | `omb-collecting` (0600) while it runs, `collecting` |
//! | collection yielded | a snapshot or a diff arrives: the collection is stopped and held again | `pendingCollections` |
//! | collection owed | a collection failed by itself | `owedCollections`; retried after 1, 2, 4, … 25 changed snapshots |
//! | snapshot failed | a capture failed twice (the second time after clearing stale locks) | `failedInARow`; that turn has no checkpoint |
//! | disabled after failure | [`FAILURES_BEFORE_OFF`] failures in a row | `disabledFolders` until the process ends |
//! | timed out | a git call ran past 120 s (or wrote more than 16 Mi characters, which the original reports the same way) | `disabledFolders` until the process ends |
//! | stopped | the caller's signal was aborted | nothing changes; the call returns its fallback |
//!
//! # Not the original's
//!
//! - A bot id that is empty, `.`, `..` or holds a `/` gets every call's fallback
//!   ([`pure::plain_bot_id`]). The original has no such check and would place, and clear, a shadow
//!   outside its checkpoints folder; its ids come from its own store.
//! - git runs in a process group of its own, not a session of its own (`setsid`), which needs
//!   `unsafe` here. A timeout or a stop reaches the same processes.
//! - [`Checkpoints::folder_status`] reads the state for tests and wiring; the original keeps it
//!   private.
//! - Windows is not ported (`taskkill`, case-insensitive comparison of protected folders, a
//!   collection that is never stopped once started).

#![cfg(unix)]

mod checkpoints;
pub mod exec;
mod fs;
pub mod js;
pub mod path;
pub mod pure;
mod refusal;
mod slots;
mod stop;

pub use checkpoints::{
    Checkpoints, FolderStatus, Options, Warn, cache_dirs_in, cache_tagged, case_renamed,
    index_checksum, index_needs_rebuild,
};
pub use exec::{Failure, GitEnv};
pub use pure::{CheckpointDiff, FAILURES_BEFORE_OFF, GC_EVERY_COMMITS};
pub use refusal::{homedir, refusal_reason, refusal_reason_at};
pub use slots::slot_limit;
pub use stop::StopSignal;
