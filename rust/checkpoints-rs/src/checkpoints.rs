//! `server/checkpoints.ts`: the shadow repository of a bot and a folder, and what the server asks of
//! it. Function for function the original's, in its order; the module-level maps of the original are
//! the fields of [`State`], one set per [`Checkpoints`].
//!
//! Best-effort, as the original: nothing here fails into the turn path. A git failure costs that
//! turn its checkpoint, three in a row turn the folder off for the session, a timeout at once.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{OnceCell, watch};
use tokio::task::JoinHandle;
use unicode_normalization::UnicodeNormalization;

use crate::exec::{Failure, GitEnv, start_git};
use crate::fs;
use crate::js;
use crate::path::{dirname, join, realpath_js, resolve};
use crate::pure::{
    self, ADD_ARGS, BASE_COMMIT_ARGS, CACHE_TAG, CACHE_TAG_SIGNATURE, COLLECTING, CheckpointDiff,
    FAILURES_BEFORE_OFF, GC_EVERY_COMMITS, GC_LOOSE_OBJECTS, GC_NEW_DATA_KIB, GIT_TIMEOUT_MS,
    GITCONFIG, Head, IGNORED_LISTING, INDEX_POINTER, INIT_ARGS, LIVE_REFS, SHORT_LOCKS,
    STAGED_LISTING, STALE_LOCK_MS, TAG_LISTING, WHOLE_PROJECT, live_ref,
};
use crate::refusal::refusal_reason;
use crate::slots::{JobSlots, slot_limit};
use crate::stop::{self, StopSignal};

/// Where warnings go: the original's `console.warn`.
pub type Warn = Arc<dyn Fn(&str) + Send + Sync>;

/// What the original fixes when its module is loaded.
#[derive(Clone)]
pub struct Options {
    /// `DATA_DIR`: the shadows live in its `checkpoints` folder.
    pub data_dir: String,
    /// The limit of `checkpointGitSlots`: git processes at once across all bots.
    pub git_slots: usize,
    /// `GIT_TIMEOUT_MS`. Shorter only in tests.
    pub git_timeout: Duration,
    /// `EXCLUDES`. Different only in the comparison's control that must fail.
    pub excludes: String,
    pub warn: Warn,
}

impl Options {
    /// The original's values: 120 s for a git call, and `OMB_CHECKPOINT_GIT_MAX` (a whole number from
    /// 1 to 64, else 4) gits at once.
    pub fn new(data_dir: &str) -> Self {
        let max = std::env::var_os("OMB_CHECKPOINT_GIT_MAX")
            .map(|raw| raw.to_string_lossy().into_owned());
        Self {
            data_dir: data_dir.to_owned(),
            git_slots: slot_limit(max.as_deref(), 4),
            git_timeout: Duration::from_millis(GIT_TIMEOUT_MS),
            excludes: pure::EXCLUDES.to_owned(),
            warn: Arc::new(|line| eprintln!("{line}")),
        }
    }
}

/// `Prepared`: what a capture reads before it stages: HEAD, and the index's paths (`staged`) and its
/// ignored ones (`ignored`), each `None` when it could not be listed.
struct Prepared {
    head: Head,
    staged: Option<String>,
    ignored: Option<String>,
}

/// `CommitResult`.
#[derive(Clone, Copy)]
struct CommitFlags {
    advanced: bool,
    compacted: bool,
}

/// A collection a snapshot found due, held until the turn's settled diff is queued or its pin is
/// released: the folder and environment `collectObsolete` runs with.
#[derive(Clone)]
struct PendingCollection {
    worktree: String,
    env: GitEnv,
}

/// The module-level state of the original, keyed by shadow as there.
#[derive(Default)]
struct State {
    /// `disabledFolders`: off for the session.
    disabled_folders: HashSet<String>,
    /// `failedInARow`.
    failed_in_a_row: HashMap<String, u32>,
    /// `indexNames`: the index file each shadow's git calls use.
    index_names: HashMap<String, String>,
    /// `chains`: the tail of each shadow's queue.
    chains: HashMap<String, watch::Receiver<bool>>,
    /// `heldPins`: the pins this process took and has not released.
    held_pins: HashMap<String, HashSet<String>>,
    /// `takenOver`: the shadows this process has taken over from the one before it.
    taken_over: HashSet<String>,
    /// `locksCleared`: the shadows whose leftover locks were looked for.
    locks_cleared: HashSet<String>,
    /// `droppedPins`: the shadows whose first use dropped pins a crashed process left.
    dropped_pins: HashSet<String>,
    /// `excludedCacheDirs`: the cache folders the shadow's exclude file names.
    excluded_cache_dirs: HashMap<String, Vec<String>>,
    /// `snapshotIndex`: the index checksum and tree of the last finished snapshot.
    snapshot_index: HashMap<String, (String, String)>,
    /// `commitsSinceGc`.
    commits_since_gc: HashMap<String, u32>,
    /// `packBaselineKib`.
    pack_baseline_kib: HashMap<String, f64>,
    /// `owedCollections`: collections that failed by themselves, with how many failed in a row.
    owed_collections: HashMap<String, u32>,
    /// `baselineBeforeCollection`: the pack baseline a due collection set aside.
    baseline_before_collection: HashMap<String, Option<f64>>,
    /// `pendingCollections`.
    pending_collections: HashMap<String, PendingCollection>,
    /// `collecting`: a collection waiting its turn in the folder's queue or running.
    collecting: HashMap<String, StopSignal>,
}

/// What this process knows of a bot's folder. Not in the original, whose state is private to its
/// module: it reads the state and changes nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderStatus {
    /// The shadow repository's folder.
    pub shadow: String,
    /// The shadow holds a repository (`.git/HEAD` is there).
    pub initialised: bool,
    /// This process has taken the shadow over (its first use here is done).
    pub taken_over: bool,
    /// Checkpoints are off for this folder until the process ends.
    pub disabled: bool,
    /// Snapshots that failed one after another.
    pub failures_in_a_row: u32,
    /// Pins taken by this process and not released.
    pub held_pins: usize,
    /// A collection is held for the turn's settled diff or release.
    pub collection_pending: bool,
    /// A collection is queued or running.
    pub collecting: bool,
    /// Collections that failed in a row and are owed.
    pub collections_owed: u32,
}

struct Inner {
    checkpoints_dir: String,
    options: Options,
    slots: Arc<JobSlots>,
    git_probe: OnceCell<bool>,
    state: Mutex<State>,
}

/// One server's checkpoints: the original's module, with its state.
#[derive(Clone)]
pub struct Checkpoints {
    inner: Arc<Inner>,
}

/// A place in a shadow's queue (`serialize`): taken when asked for, and given up when dropped.
struct Ticket {
    before: Option<watch::Receiver<bool>>,
    _done: watch::Sender<bool>,
}

impl Ticket {
    /// Resolves once everything queued before this ticket has ended.
    async fn turn(&mut self) {
        if let Some(mut before) = self.before.take() {
            // A dropped sender is an ended operation.
            let _ = before.wait_for(|done| *done).await;
        }
    }
}

fn now_ms() -> f64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(since) => (since.as_secs_f64() * 1000.0).floor(),
        Err(_) => 0.0,
    }
}

fn throw_if_aborted(signal: Option<&StopSignal>) -> Result<(), Failure> {
    if stop::aborted(signal) {
        Err(Failure::aborted())
    } else {
        Ok(())
    }
}

/// A task's result, or the failure of a task that could not finish.
async fn joined<T>(task: JoinHandle<Result<T, Failure>>) -> Result<T, Failure> {
    match task.await {
        Ok(result) => result,
        Err(err) => Err(Failure::error(err.to_string())),
    }
}

/// `cacheTagged(cwd, directory)`: the folder holds a standard `CACHEDIR.TAG`.
pub fn cache_tagged(cwd: &str, directory: &str) -> bool {
    let path = join(&[cwd, directory, CACHE_TAG]);
    let Ok(stat) = std::fs::symlink_metadata(&path) else {
        return false;
    };
    stat.is_file()
        && stat.len() <= 4096
        && fs::read_utf8(&path).is_ok_and(|text| text.starts_with(CACHE_TAG_SIGNATURE))
}

/// `cacheDirsIn(cwd, listing)`: the tagged cache folders among a listing of tag files, sorted as
/// JavaScript sorts strings.
pub fn cache_dirs_in(cwd: &str, listing: &str) -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    for directory in pure::cache_dir_candidates(listing) {
        if !dirs.contains(&directory) && cache_tagged(cwd, &directory) {
            dirs.push(directory);
        }
    }
    dirs.sort_by(|left, right| js::compare_utf16(left, right));
    dirs
}

/// `indexChecksum(env)`: the checksum git ends its index file with, `None` when there is none.
pub fn index_checksum(index_file: &str) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(index_file).ok()?;
    let size = file.metadata().ok()?.len();
    if size < 32 {
        return None;
    }
    let mut end = [0u8; 20];
    file.seek(SeekFrom::Start(size - 20)).ok()?;
    file.read_exact(&mut end).ok()?;
    if end.iter().all(|byte| *byte == 0) {
        return None;
    }
    Some(end.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The names in a folder, as they are and folded to lower case; `None` for a folder that could not be read.
type Listings<'a> = HashMap<&'a str, Option<(HashSet<String>, HashSet<String>)>>;

/// `caseRenamed(cwd, paths)`: a staged path whose spelling in the folder now differs by case only.
/// Names compare in NFC.
pub fn case_renamed(cwd: &str, paths: &[String]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let mut pending: Vec<&str> = vec![""];
    let mut seen: HashSet<&str> = HashSet::from([""]);
    for path in paths {
        for parent in pure::parent_prefixes(path) {
            if seen.insert(parent) {
                pending.push(parent);
            }
        }
    }
    let mut listings: Listings<'_> = HashMap::new();
    for dir in pending {
        let names = std::fs::read_dir(join(&[cwd, dir])).and_then(|entries| {
            entries
                .map(|entry| {
                    entry.map(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .nfc()
                            .collect::<String>()
                    })
                })
                .collect::<Result<HashSet<String>, _>>()
        });
        listings.insert(
            dir,
            names.ok().map(|exact| {
                let folded = exact.iter().map(|name| name.to_lowercase()).collect();
                (exact, folded)
            }),
        );
    }
    fn renamed<'a>(
        path: &'a str,
        is_folder: bool,
        listings: &Listings<'_>,
        folders: &mut HashMap<&'a str, bool>,
    ) -> bool {
        if is_folder && let Some(known) = folders.get(path) {
            return *known;
        }
        let (parent, name) = match path.rfind('/') {
            Some(slash) => (&path[..slash], &path[slash + 1..]),
            None => ("", path),
        };
        let name: String = name.nfc().collect();
        let verdict = match listings.get(parent).and_then(Option::as_ref) {
            None => false,
            Some((exact, folded)) => {
                if !exact.contains(&name) {
                    folded.contains(&name.to_lowercase())
                } else {
                    !parent.is_empty() && renamed(parent, true, listings, folders)
                }
            }
        };
        if is_folder {
            folders.insert(path, verdict);
        }
        verdict
    }
    let mut folders = HashMap::new();
    paths
        .iter()
        .any(|path| renamed(path, false, &listings, &mut folders))
}

/// `indexNeedsRebuild(cwd, prepared)`: would an incremental `git add -A` differ from a rebuilt index?
/// Only when a tracked path became ignored or cache-tagged, a folder became or stopped being a
/// nested repository, or (macOS) a path was renamed by case only.
pub fn index_needs_rebuild(cwd: &str, staged: Option<&str>, ignored: Option<&str>) -> bool {
    let (Some(staged), Some("")) = (staged, ignored) else {
        return true;
    };
    let found = pure::staged_paths(staged);
    if found
        .gitlinks
        .iter()
        .any(|path| !fs::exists(&join(&[cwd, path, ".git"])))
    {
        return true;
    }
    if found
        .parents
        .iter()
        .any(|dir| fs::exists(&join(&[cwd, dir, ".git"])))
    {
        return true;
    }
    cfg!(any(target_os = "macos", windows)) && case_renamed(cwd, &found.paths)
}

impl Checkpoints {
    /// The checkpoints of the server whose data folder is `data_dir`, with the original's limits.
    pub fn new(data_dir: &str) -> Self {
        Self::with_options(Options::new(data_dir))
    }

    pub fn with_options(options: Options) -> Self {
        Self {
            inner: Arc::new(Inner {
                checkpoints_dir: join(&[&options.data_dir, "checkpoints"]),
                slots: JobSlots::new(options.git_slots),
                options,
                git_probe: OnceCell::new(),
                state: Mutex::new(State::default()),
            }),
        }
    }

    /// `CHECKPOINTS_DIR`.
    pub fn checkpoints_dir(&self) -> &str {
        &self.inner.checkpoints_dir
    }

    /// `snapshot(botId, cwd, label, signal, { pin })`: the folder as a commit of its shadow, and the
    /// commit's hash; `None` when no checkpoint was taken. Never fails. With `pin`, the commit stays
    /// reachable through later snapshots until `release(pin)`.
    pub async fn snapshot(
        &self,
        bot_id: &str,
        cwd: &str,
        label: &str,
        signal: Option<&StopSignal>,
        pin: Option<&str>,
    ) -> Option<String> {
        let inner = &self.inner;
        if stop::aborted(signal) {
            return None;
        }
        if !inner.git_available().await {
            return None;
        }
        let (worktree, shadow) = inner.usable_folder(bot_id, cwd)?;
        inner.yield_collection(&shadow);
        let env = inner.git_env(&shadow, &worktree);
        let ticket = inner.enqueue(&shadow);
        let task = inner.clone().snapshot_queued(
            ticket,
            bot_id.to_owned(),
            worktree,
            shadow,
            env,
            label.to_owned(),
            pin.map(str::to_owned),
            signal.cloned(),
        );
        tokio::spawn(task).await.ok().flatten()
    }

    /// `prime(botId, cwd, signal)`: ahead of a turn, reads the folder into the shadow's index, so the
    /// turn's own snapshot finds its files already read. Moves no ref. Never fails; only a timeout
    /// changes anything for later snapshots.
    pub async fn prime(&self, bot_id: &str, cwd: &str, signal: Option<&StopSignal>) -> bool {
        let inner = &self.inner;
        if stop::aborted(signal) || !inner.git_available().await {
            return false;
        }
        let Some((worktree, shadow)) = inner.usable_folder(bot_id, cwd) else {
            return false;
        };
        let env = inner.git_env(&shadow, &worktree);
        let ticket = inner.enqueue(&shadow);
        let task = inner.clone().prime_queued(
            ticket,
            bot_id.to_owned(),
            worktree,
            shadow,
            env,
            signal.cloned(),
        );
        tokio::spawn(task).await.unwrap_or(false)
    }

    /// `quiet(botId)`: resolves once no git of this process is running or waiting on any of the
    /// bot's shadows: its folder can then be removed. A collection queued or running there is
    /// stopped first.
    pub async fn quiet(&self, bot_id: &str) {
        let prefix = format!("{}/", join(&[&self.inner.checkpoints_dir, bot_id]));
        let tails: Vec<watch::Receiver<bool>> = {
            let state = self.inner.state();
            for (shadow, stop) in &state.collecting {
                if shadow.starts_with(&prefix) {
                    stop.abort();
                }
            }
            state
                .chains
                .iter()
                .filter(|(shadow, _)| shadow.starts_with(&prefix))
                .map(|(_, tail)| tail.clone())
                .collect()
        };
        for mut tail in tails {
            let _ = tail.wait_for(|done| *done).await;
        }
    }

    /// `stopCollections()`: at shutdown, no collection is left running behind the server.
    pub fn stop_collections(&self) {
        for stop in self.inner.state().collecting.values() {
            stop.abort();
        }
    }

    /// `release(botId, cwd, pin)`: drops a pin, queued behind the shadow's pending operations, so a
    /// diff already queued still finds its commit.
    pub async fn release(&self, bot_id: &str, cwd: &str, pin: &str) {
        let inner = &self.inner;
        if !inner.git_available().await {
            return;
        }
        let failure = match inner.release_start(bot_id, cwd, pin) {
            Ok(None) => return,
            Ok(Some(task)) => match task.await {
                Ok(Ok(())) => return,
                Ok(Err(failure)) => failure,
                Err(err) => Failure::error(err.to_string()),
            },
            Err(failure) => failure,
        };
        inner.warn(&format!(
            "checkpoint pin not released for bot {bot_id}: {}",
            failure.message
        ));
    }

    /// `diffWorkingTree(botId, cwd, fromHash, signal)`: the paths changed, added and deleted in the
    /// folder since the checkpoint `fromHash`; `None` when it cannot be told.
    pub async fn diff_working_tree(
        &self,
        bot_id: &str,
        cwd: &str,
        from_hash: &str,
        signal: Option<&StopSignal>,
    ) -> Option<CheckpointDiff> {
        let inner = &self.inner;
        if stop::aborted(signal) || !pure::is_commit_hash(from_hash) {
            return None;
        }
        if !inner.git_available().await {
            return None;
        }
        let (worktree, shadow) = inner.usable_folder(bot_id, cwd)?;
        inner.yield_collection(&shadow);
        let env = inner.git_env(&shadow, &worktree);
        let ticket = inner.enqueue(&shadow);
        // The collection this turn's snapshot left pending runs behind this diff.
        inner.release_collection(&shadow);
        let task = inner.clone().diff_queued(
            ticket,
            bot_id.to_owned(),
            worktree,
            shadow,
            env,
            from_hash.to_owned(),
            signal.cloned(),
        );
        tokio::spawn(task).await.ok().flatten()
    }

    /// What this process knows of the bot's folder; `None` for a folder that is refused or cannot be
    /// resolved. Not in the original.
    pub fn folder_status(&self, bot_id: &str, cwd: &str) -> Option<FolderStatus> {
        if refusal_reason(cwd).is_some() {
            return None;
        }
        let (_, shadow) = self.inner.folder_shadow(bot_id, cwd)?;
        let state = self.inner.state();
        Some(FolderStatus {
            initialised: fs::exists(&join(&[&shadow, ".git", "HEAD"])),
            taken_over: state.taken_over.contains(&shadow),
            disabled: state.disabled_folders.contains(&shadow),
            failures_in_a_row: state.failed_in_a_row.get(&shadow).copied().unwrap_or(0),
            held_pins: state.held_pins.get(&shadow).map_or(0, HashSet::len),
            collection_pending: state.pending_collections.contains_key(&shadow),
            collecting: state.collecting.contains_key(&shadow),
            collections_owed: state.owed_collections.get(&shadow).copied().unwrap_or(0),
            shadow,
        })
    }
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn warn(&self, line: &str) {
        (self.options.warn)(line);
    }

    /// `disableFolder`.
    fn disable_folder(&self, shadow: &str, bot_id: &str, worktree: &str, message: &str) {
        if !self.state().disabled_folders.insert(shadow.to_owned()) {
            return;
        }
        self.warn(&format!(
            "workspace checkpoints disabled for bot {bot_id} in {worktree} this session: {message}"
        ));
    }

    /// `snapshotFailed`: one failure costs that turn its checkpoint and nothing else;
    /// `FAILURES_BEFORE_OFF` in a row turn the folder off for the session.
    fn snapshot_failed(&self, shadow: &str, bot_id: &str, worktree: &str, message: &str) {
        let failures = {
            let mut state = self.state();
            let failures = state.failed_in_a_row.get(shadow).copied().unwrap_or(0) + 1;
            state.failed_in_a_row.insert(shadow.to_owned(), failures);
            // The next use looks again for a lock a stopped git left.
            state.locks_cleared.remove(shadow);
            failures
        };
        if failures >= FAILURES_BEFORE_OFF {
            self.disable_folder(shadow, bot_id, worktree, message);
        } else {
            self.warn(&format!(
                "workspace checkpoint not taken for bot {bot_id} in {worktree}: {message}"
            ));
        }
    }

    /// `folderShadow`: the folder's real path as JavaScript resolves it, and its shadow. `None` also
    /// for a bot id that does not name one folder (see [`pure::plain_bot_id`]; not in the original).
    fn folder_shadow(&self, bot_id: &str, cwd: &str) -> Option<(String, String)> {
        if !pure::plain_bot_id(bot_id) {
            return None;
        }
        let worktree = realpath_js(&resolve(&[cwd])).ok()?;
        let shadow = pure::shadow_dir(&self.checkpoints_dir, bot_id, &worktree);
        Some((worktree, shadow))
    }

    /// `usableFolder`.
    fn usable_folder(&self, bot_id: &str, cwd: &str) -> Option<(String, String)> {
        if refusal_reason(cwd).is_some() {
            return None;
        }
        let (worktree, shadow) = self.folder_shadow(bot_id, cwd)?;
        if self.state().disabled_folders.contains(&shadow) {
            return None;
        }
        Some((worktree, shadow))
    }

    /// `gitAvailable()`: `git --version` once per process, with five seconds to answer.
    async fn git_available(&self) -> bool {
        *self
            .git_probe
            .get_or_init(|| async {
                let mut git = tokio::process::Command::new("git");
                git.arg("--version")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true);
                let Ok(child) = git.spawn() else {
                    return false;
                };
                matches!(
                    tokio::time::timeout(Duration::from_millis(5_000), child.wait_with_output()).await,
                    Ok(Ok(output)) if output.status.success()
                )
            })
            .await
    }

    /// `indexName(shadow)`: `index`, or the one `leaveLockedIndex` moved the shadow to.
    fn index_name(&self, shadow: &str) -> String {
        if let Some(name) = self.state().index_names.get(shadow) {
            return name.clone();
        }
        let pointer = fs::read_utf8(&join(&[shadow, ".git", INDEX_POINTER])).ok();
        let name = pure::index_name_from(pointer.as_deref());
        self.state()
            .index_names
            .insert(shadow.to_owned(), name.clone());
        name
    }

    /// `gitEnv(shadow, cwd)` over this process's environment.
    fn git_env(&self, shadow: &str, cwd: &str) -> GitEnv {
        pure::git_env(std::env::vars_os(), shadow, cwd, &self.index_name(shadow))
    }

    /// `runGit`: one git call in a slot of its own. The slot's place is taken here, so gits start in
    /// the order they were asked for; the returned future runs it.
    fn run_git(
        self: &Arc<Self>,
        args: &[&str],
        cwd: &str,
        env: &GitEnv,
        signal: Option<&StopSignal>,
        input: Option<&str>,
    ) -> impl Future<Output = Result<String, Failure>> + Send + 'static + use<> {
        let place = self.slots.place(signal);
        let slots = self.slots.clone();
        let timeout = self.options.git_timeout;
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let (cwd, env) = (cwd.to_owned(), env.clone());
        let (signal, input) = (signal.cloned(), input.map(str::to_owned));
        async move {
            let Some(_slot) = slots.enter(place, signal.as_ref()).await else {
                return Err(Failure::aborted());
            };
            start_git(
                &args,
                &cwd,
                &env,
                signal.as_ref(),
                input.as_deref(),
                timeout,
            )
            .await
        }
    }

    /// `serialize(key, fn)`: one operation at a time per shadow, in the order they were queued.
    fn enqueue(&self, shadow: &str) -> Ticket {
        Self::enqueue_in(&mut self.state(), shadow)
    }

    fn enqueue_in(state: &mut State, shadow: &str) -> Ticket {
        let (done, tail) = watch::channel(false);
        Ticket {
            before: state.chains.insert(shadow.to_owned(), tail),
            _done: done,
        }
    }

    /// `clearStaleLocks(shadow, staleMs)`: a crash, or Windows ending a stopped git, leaves a lock that
    /// would fail every later snapshot. A lock younger than `stale_ms` is waited for until it goes or
    /// reaches that age. Zero only where every git this process started on the shadow has ended.
    async fn clear_stale_locks(&self, shadow: &str, stale_ms: f64) -> Result<(), Failure> {
        if stale_ms > 0.0 && self.state().locks_cleared.contains(shadow) {
            return Ok(());
        }
        let dir = join(&[shadow, ".git"]);
        let pins: Vec<String> = std::fs::read_dir(join(&[&dir, LIVE_REFS]))
            .and_then(|entries| {
                entries
                    .map(|entry| {
                        entry.map(|entry| entry.file_name().to_string_lossy().into_owned())
                    })
                    .collect::<Result<Vec<String>, _>>()
            })
            .map(|names| {
                names
                    .iter()
                    .filter(|name| name.ends_with(".lock"))
                    .map(|name| join(&[LIVE_REFS, name]))
                    .collect()
            })
            .unwrap_or_default();
        for name in SHORT_LOCKS
            .iter()
            .map(|name| (*name).to_owned())
            .chain(pins)
        {
            let path = join(&[&dir, &name]);
            while let Some(modified) = fs::mtime_ms(&path)? {
                let age = now_ms() - modified;
                if age < 0.0 || age >= stale_ms {
                    fs::rm_force(&path)?;
                    break;
                }
                let wait = (stale_ms - age).clamp(1.0, 250.0);
                tokio::time::sleep(Duration::from_secs_f64(wait / 1000.0)).await;
            }
        }
        self.state().locks_cleared.insert(shadow.to_owned());
        Ok(())
    }

    /// `outlastCollection(shadow)`: a collection outlives a server that dies, and what the next server
    /// writes must be newer than the second it prunes up to.
    async fn outlast_collection(&self, shadow: &str) -> Result<(), Failure> {
        let marker = join(&[shadow, ".git", COLLECTING]);
        let Ok(text) = fs::read_utf8(&marker) else {
            return Ok(());
        };
        let until = js::number(&text);
        let now = || (now_ms() / 1000.0).floor();
        // A second from a clock since set back is not waited for.
        if js::is_safe_integer(until) && until - now() <= 2.0 {
            while now() <= until {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        fs::rm_force(&marker)
    }

    /// `makeShadow(shadow, cwd)`: a shadow is made beside its place and moved there whole, so nothing
    /// that stops this process part-way leaves a shadow git cannot open.
    async fn make_shadow(self: &Arc<Self>, shadow: &str, cwd: &str) -> Result<(), Failure> {
        if fs::exists(&join(&[shadow, ".git", "HEAD"])) {
            return Ok(());
        }
        let draft = format!("{shadow}.{}.new", std::process::id());
        for stale in [&draft, shadow] {
            fs::rm_recursive_force(stale)?;
        }
        fs::mkdir_recursive(&draft, Some(0o700))?;
        fs::write_file(
            &join(&[&draft, "gitconfig"]),
            GITCONFIG.as_bytes(),
            Some(0o600),
        )?;
        fs::write_file(&join(&[&draft, "gitconfig_empty"]), b"", Some(0o600))?;
        let env = self.git_env(&draft, cwd);
        // --template= keeps the user's init.templateDir hooks/config out
        self.run_git(&INIT_ARGS, cwd, &env, None, None).await?;
        self.run_git(&BASE_COMMIT_ARGS, cwd, &env, None, None)
            .await?;
        std::fs::rename(&draft, shadow).map_err(|err| {
            let mut failure = fs::node_error(&err, "rename", &draft);
            failure.message.push_str(&format!(" -> '{shadow}'"));
            failure
        })
    }

    /// `sweepLiveRefs`: pins outlive a crashed process, so the first use of a shadow in this process
    /// drops every leftover pin.
    async fn sweep_live_refs(
        self: &Arc<Self>,
        cwd: &str,
        env: &GitEnv,
        shadow: &str,
    ) -> Result<(), Failure> {
        let listed = self
            .run_git(
                &["for-each-ref", "--format=%(refname)", LIVE_REFS],
                cwd,
                env,
                None,
                None,
            )
            .await?;
        let stale: Vec<&str> = listed.split('\n').filter(|name| !name.is_empty()).collect();
        for name in &stale {
            self.run_git(&["update-ref", "-d", name], cwd, env, None, None)
                .await?;
        }
        if !stale.is_empty() {
            self.state().dropped_pins.insert(shadow.to_owned());
        }
        Ok(())
    }

    /// `takeOver`: a shadow's first use in this process, whole or not at all: nothing here is stopped
    /// part-way by a turn's or a read-ahead's signal.
    async fn take_over(
        self: &Arc<Self>,
        shadow: &str,
        cwd: &str,
        env: &mut GitEnv,
    ) -> Result<(), Failure> {
        if self.state().taken_over.contains(shadow) {
            return Ok(());
        }
        fs::mkdir_recursive(&dirname(shadow), Some(0o700))?;
        self.make_shadow(shadow, cwd).await?;
        fs::write_file(
            &join(&[shadow, "gitconfig"]),
            GITCONFIG.as_bytes(),
            Some(0o600),
        )?;
        fs::write_file(&join(&[shadow, "gitconfig_empty"]), b"", Some(0o600))?;
        self.outlast_collection(shadow).await?;
        self.clear_stale_locks(shadow, STALE_LOCK_MS).await?;
        self.leave_locked_index(shadow, env)?;
        self.drop_abandoned_index(shadow);
        self.sweep_live_refs(cwd, env, shadow).await?;
        self.state().taken_over.insert(shadow.to_owned());
        Ok(())
    }

    /// `leaveLockedIndex`: a lock on the index at a shadow's first use belongs to a git this process
    /// never started. That index is no longer this process's to write, so the shadow moves to a copy
    /// under a new name, which no other git knows.
    fn leave_locked_index(&self, shadow: &str, env: &mut GitEnv) -> Result<(), Failure> {
        let dir = join(&[shadow, ".git"]);
        let current = self.index_name(shadow);
        if !fs::exists(&join(&[&dir, &format!("{current}.lock")])) {
            return Ok(());
        }
        let next = format!("index-{}", js::base36(now_ms() as u64));
        let pointer = fs::read_utf8(&join(&[&dir, INDEX_POINTER])).unwrap_or_default();
        let before = pure::index_before_from(&pointer);
        if pure::is_index_name(before) && before != "index" {
            for name in [before.to_owned(), format!("{before}.lock")] {
                fs::rm_force(&join(&[&dir, &name]))?;
            }
        }
        let _ = std::fs::copy(join(&[&dir, &current]), join(&[&dir, &next]));
        fs::write_file(
            &join(&[&dir, INDEX_POINTER]),
            format!("{next}\n{current}\n").as_bytes(),
            Some(0o600),
        )?;
        self.state()
            .index_names
            .insert(shadow.to_owned(), next.clone());
        env.insert("GIT_INDEX_FILE".into(), join(&[&dir, &next]).into());
        Ok(())
    }

    /// `dropAbandonedIndex`: the index a shadow moved away from names objects nothing keeps any more.
    fn drop_abandoned_index(&self, shadow: &str) {
        let Ok(pointer) = fs::read_utf8(&join(&[shadow, ".git", INDEX_POINTER])) else {
            return;
        };
        let current = pointer.split('\n').next().unwrap_or("");
        let before = pure::index_before_from(&pointer);
        if pure::is_index_name(before) && before != current {
            let _ = fs::rm_force(&join(&[shadow, ".git", before]));
        }
    }

    /// `readHead`. The git call is asked for here; the returned future reads its answer.
    fn read_head(
        self: &Arc<Self>,
        cwd: &str,
        env: &GitEnv,
        signal: Option<&StopSignal>,
    ) -> impl Future<Output = Result<Head, Failure>> + Send + 'static + use<> {
        let log = self.run_git(
            &["log", "-2", "--format=%H %T %P", "HEAD"],
            cwd,
            env,
            signal,
            None,
        );
        async move { pure::parse_head(&log.await?) }
    }

    /// `baseHead`: the empty commit every snapshot is made on.
    async fn base_head(
        self: &Arc<Self>,
        cwd: &str,
        env: &GitEnv,
        signal: Option<&StopSignal>,
    ) -> Result<Head, Failure> {
        self.run_git(&BASE_COMMIT_ARGS, cwd, env, signal, None)
            .await?;
        self.read_head(cwd, env, signal).await
    }

    fn exclude_file(shadow: &str) -> String {
        join(&[shadow, ".git", "info", "exclude"])
    }

    /// `scanCacheDirs`: the exclude file with only the fixed list, the scan under it, then the file
    /// with what the scan found.
    async fn scan_cache_dirs(
        self: &Arc<Self>,
        cwd: &str,
        env: &GitEnv,
        shadow: &str,
        signal: Option<&StopSignal>,
    ) -> Result<Vec<String>, Failure> {
        let excludes = &self.options.excludes;
        fs::write_file(&Self::exclude_file(shadow), excludes.as_bytes(), None)?;
        let tags = self.run_git(&TAG_LISTING, cwd, env, signal, None).await?;
        let dirs = cache_dirs_in(cwd, &tags);
        fs::write_file(
            &Self::exclude_file(shadow),
            pure::exclude_file(excludes, &dirs).as_bytes(),
            None,
        )?;
        Ok(dirs)
    }

    /// `list` of `prepare`: a listing, `None` when it failed for a reason other than a timeout or a
    /// stop.
    fn list(
        self: &Arc<Self>,
        args: &[&str],
        cwd: &str,
        env: &GitEnv,
        signal: Option<&StopSignal>,
    ) -> impl Future<Output = Result<Option<String>, Failure>> + Send + 'static + use<> {
        let listing = self.run_git(args, cwd, env, signal, None);
        let signal = signal.cloned();
        async move {
            match listing.await {
                Ok(out) => Ok(Some(out)),
                Err(failure) if failure.timeout || stop::aborted(signal.as_ref()) => Err(failure),
                Err(_) => Ok(None),
            }
        }
    }

    /// `prepare`: the first use in a process writes the shadow's exclude file, so a new exclude list
    /// reaches existing shadows. Later uses find the exclude file naming the cache folders of the
    /// pass before, so the listings that read it run beside the scan that checks it, and run again
    /// only when the scan disagrees.
    async fn prepare(
        self: &Arc<Self>,
        cwd: &str,
        env: &mut GitEnv,
        shadow: &str,
        signal: Option<&StopSignal>,
    ) -> Result<Prepared, Failure> {
        throw_if_aborted(signal)?;
        self.take_over(shadow, cwd, env).await?;
        self.clear_stale_locks(shadow, STALE_LOCK_MS).await?;
        throw_if_aborted(signal)?;
        env.insert(
            "GIT_INDEX_FILE".into(),
            join(&[shadow, ".git", &self.index_name(shadow)]).into(),
        );
        let env = &*env;
        let known = self.state().excluded_cache_dirs.get(shadow).cloned();
        if let Some(known) = known {
            // As Promise.all: all four run, and the first to fail fails the pass while the rest end.
            let tags = tokio::spawn(self.run_git(&TAG_LISTING, cwd, env, signal, None));
            let read = tokio::spawn(self.read_head(cwd, env, signal));
            let staged = tokio::spawn(self.list(&STAGED_LISTING, cwd, env, signal));
            let ignored = tokio::spawn(self.list(&IGNORED_LISTING, cwd, env, signal));
            let (tags, read, staged, ignored) = tokio::try_join!(
                joined(tags),
                async { Ok(joined(read).await.ok()) },
                joined(staged),
                joined(ignored)
            )?;
            let head = match read {
                Some(head) => head,
                None => self.base_head(cwd, env, signal).await?,
            };
            // The scan skips what the file already excludes, so those are checked where they stand.
            let mut dirs = cache_dirs_in(cwd, &tags);
            for directory in &known {
                if !dirs.contains(directory) && cache_tagged(cwd, directory) {
                    dirs.push(directory.clone());
                }
            }
            dirs.sort_by(|left, right| js::compare_utf16(left, right));
            if dirs == known {
                return Ok(Prepared {
                    head,
                    staged,
                    ignored,
                });
            }
            self.state().excluded_cache_dirs.remove(shadow);
            let scanned = self.scan_cache_dirs(cwd, env, shadow, signal).await?;
            self.state()
                .excluded_cache_dirs
                .insert(shadow.to_owned(), scanned);
            let ignored = self.list(&IGNORED_LISTING, cwd, env, signal).await?;
            return Ok(Prepared {
                head,
                staged,
                ignored,
            });
        }
        fs::mkdir_recursive(&join(&[shadow, ".git", "info"]), None)?;
        let head_read = tokio::spawn(self.read_head(cwd, env, signal));
        let dirs = self.scan_cache_dirs(cwd, env, shadow, signal).await?;
        let head = match joined(head_read).await {
            Ok(head) => head,
            Err(_) => self.base_head(cwd, env, signal).await?,
        };
        let staged = tokio::spawn(self.list(&STAGED_LISTING, cwd, env, signal));
        let ignored = tokio::spawn(self.list(&IGNORED_LISTING, cwd, env, signal));
        let (staged, ignored) = tokio::try_join!(joined(staged), joined(ignored))?;
        self.state()
            .excluded_cache_dirs
            .insert(shadow.to_owned(), dirs);
        Ok(Prepared {
            head,
            staged,
            ignored,
        })
    }

    /// `stageWorkTree`. A folder no snapshot has been made of is read whole, so its files go into one
    /// pack as they are read, not into an object file each.
    async fn stage_work_tree(
        self: &Arc<Self>,
        cwd: &str,
        env: &GitEnv,
        prepared: &Prepared,
        signal: Option<&StopSignal>,
    ) -> Result<(), Failure> {
        let (folder, staged, ignored) = (
            cwd.to_owned(),
            prepared.staged.clone(),
            prepared.ignored.clone(),
        );
        let rebuild = tokio::task::spawn_blocking(move || {
            index_needs_rebuild(&folder, staged.as_deref(), ignored.as_deref())
        })
        .await
        .unwrap_or(true);
        if rebuild {
            self.run_git(&["read-tree", "--empty"], cwd, env, signal, None)
                .await?;
        }
        let unread = prepared.staged.as_deref() == Some("")
            && prepared.head.base.as_deref() == Some(prepared.head.hash.as_str());
        if unread {
            let mut whole = env.clone();
            for (name, value) in WHOLE_PROJECT {
                whole.insert(name.into(), value.into());
            }
            self.run_git(&ADD_ARGS, cwd, &whole, signal, None).await?;
        } else {
            self.run_git(&ADD_ARGS, cwd, env, signal, None).await?;
        }
        Ok(())
    }

    /// `dropIndexLock`: after a git of this process was stopped in a way that let it clean nothing up.
    fn drop_index_lock(env: &GitEnv) {
        if let Some(index) = env.get(std::ffi::OsStr::new("GIT_INDEX_FILE")) {
            let _ = fs::rm_force(&format!("{}.lock", index.to_string_lossy()));
        }
    }

    fn index_checksum(env: &GitEnv) -> Option<String> {
        index_checksum(
            &env.get(std::ffi::OsStr::new("GIT_INDEX_FILE"))?
                .to_string_lossy(),
        )
    }

    /// `writeTree`: an index can name an object the shadow has lost. Read from nothing, the folder's
    /// files are all written again.
    async fn write_tree(
        self: &Arc<Self>,
        cwd: &str,
        env: &GitEnv,
        signal: Option<&StopSignal>,
    ) -> Result<String, Failure> {
        match self.run_git(&["write-tree"], cwd, env, signal, None).await {
            Ok(tree) => Ok(js::trim(&tree).to_owned()),
            Err(failure) if failure.timeout || stop::aborted(signal) => Err(failure),
            Err(_) => {
                self.run_git(&["read-tree", "--empty"], cwd, env, signal, None)
                    .await?;
                self.run_git(&ADD_ARGS, cwd, env, signal, None).await?;
                let tree = self
                    .run_git(&["write-tree"], cwd, env, signal, None)
                    .await?;
                Ok(js::trim(&tree).to_owned())
            }
        }
    }

    /// `commitAll`: a partial capture never replaces the last usable checkpoint (`None`). With `pin`,
    /// the pin goes on the commit HEAD names while the folder is staged, and moves with HEAD in one
    /// ref transaction when the folder had changed.
    #[allow(clippy::too_many_arguments)]
    async fn commit_all(
        self: &Arc<Self>,
        cwd: &str,
        env: &GitEnv,
        shadow: &str,
        prepared: &Prepared,
        label: &str,
        pin: Option<&str>,
        signal: Option<&StopSignal>,
    ) -> Result<Option<(String, CommitFlags)>, Failure> {
        let head = &prepared.head;
        let early = pin.filter(|_| head.base.is_some());
        let pinned = early.map(|pin| {
            tokio::spawn(self.run_git(
                &["update-ref", &live_ref(pin), &head.hash],
                cwd,
                env,
                None,
                None,
            ))
        });
        let staged = self.stage_work_tree(cwd, env, prepared, signal).await;
        let pin_failure = match pinned {
            Some(pinned) => joined(pinned).await.err(),
            None => None,
        };
        let unpin = async || {
            if let (Some(pin), None) = (early, &pin_failure) {
                let _ = self
                    .run_git(&["update-ref", "-d", &live_ref(pin)], cwd, env, None, None)
                    .await;
            }
        };
        if let Err(failure) = staged {
            unpin().await;
            Self::drop_index_lock(env);
            return if failure.timeout {
                Err(failure)
            } else {
                Ok(None)
            };
        }
        let committed: Result<(String, CommitFlags), Failure> = async {
            if let Some(failure) = pin_failure.clone() {
                return Err(failure);
            }
            let staged = Self::index_checksum(env);
            let last = self.state().snapshot_index.get(shadow).cloned();
            let tree = match (&staged, last) {
                (Some(staged), Some((checksum, tree))) if *staged == checksum => tree,
                _ => self.write_tree(cwd, env, signal).await?,
            };
            let changed = tree != head.tree;
            let mut hash = head.hash.clone();
            if changed || head.base.is_none() {
                let base = match &head.base {
                    Some(base) => base.clone(),
                    None => {
                        let roots = self
                            .run_git(
                                &["rev-list", "--max-parents=0", "HEAD"],
                                cwd,
                                env,
                                signal,
                                None,
                            )
                            .await?;
                        js::trim(&roots).to_owned()
                    }
                };
                let message = if changed {
                    label.to_owned()
                } else {
                    let shown = self
                        .run_git(
                            &["show", "-s", "--format=%B", "HEAD"],
                            cwd,
                            env,
                            signal,
                            None,
                        )
                        .await?;
                    js::trim(&shown).to_owned()
                };
                // Parent only the empty marker: keeping the previous commit as an ancestor would retain every old tree.
                let made = self
                    .run_git(
                        &["commit-tree", &tree, "-p", &base, "-m", &message],
                        cwd,
                        env,
                        signal,
                        None,
                    )
                    .await?;
                hash = js::trim(&made).to_owned();
            }
            let advanced = hash != head.hash;
            let mut updates = String::new();
            if advanced {
                updates.push_str(&format!("update HEAD {hash} {}\n", head.hash));
            }
            if let Some(pin) = pin.filter(|pin| !pin.is_empty())
                && (advanced || early.is_none())
            {
                updates.push_str(&format!("update {} {hash}\n", live_ref(pin)));
            }
            if !updates.is_empty() {
                self.run_git(&["update-ref", "--stdin"], cwd, env, signal, Some(&updates))
                    .await?;
            }
            // write-tree may have rewritten the index, so its checksum is read again.
            match Self::index_checksum(env) {
                None => self.state().snapshot_index.remove(shadow),
                Some(checksum) => self
                    .state()
                    .snapshot_index
                    .insert(shadow.to_owned(), (checksum, tree)),
            };
            let flags = CommitFlags {
                advanced,
                compacted: advanced && head.base.is_none(),
            };
            Ok((hash, flags))
        }
        .await;
        match committed {
            Ok(result) => Ok(Some(result)),
            Err(failure) => {
                unpin().await;
                Err(failure)
            }
        }
    }

    /// `releaseCollection`: queued behind the folder's operations, runs what a snapshot has held by
    /// then.
    fn release_collection(self: &Arc<Self>, shadow: &str) {
        let (stop, mut ticket) = {
            let mut state = self.state();
            if state
                .collecting
                .get(shadow)
                .is_some_and(|stop| !stop.aborted())
            {
                return;
            }
            let stop = StopSignal::new();
            state.collecting.insert(shadow.to_owned(), stop.clone());
            (stop, Self::enqueue_in(&mut state, shadow))
        };
        let (inner, shadow) = (self.clone(), shadow.to_owned());
        tokio::spawn(async move {
            ticket.turn().await;
            let collect = {
                let mut state = inner.state();
                if stop.aborted() {
                    None
                } else {
                    state.pending_collections.remove(&shadow)
                }
            };
            if let Some(collect) = collect {
                inner
                    .collect_obsolete(&shadow, &collect.worktree, &collect.env, &stop)
                    .await;
            }
            let mut state = inner.state();
            if state
                .collecting
                .get(&shadow)
                .is_some_and(|now| now.same(&stop))
            {
                state.collecting.remove(&shadow);
            }
            drop(state);
            drop(ticket);
        });
    }

    /// `yieldCollection`: nobody's message or digest waits for a collection: one queued or running
    /// makes way, and is held again.
    fn yield_collection(&self, shadow: &str) {
        if let Some(stop) = self.state().collecting.get(shadow) {
            stop.abort();
        }
    }

    /// `collectionDue`: after `GC_EVERY_COMMITS` changed snapshots, when pins or legacy history were
    /// freed, when a failed collection is owed, or when loose objects or new data pass their limits.
    async fn collection_due(
        self: &Arc<Self>,
        shadow: &str,
        result: CommitFlags,
        cwd: &str,
        env: &GitEnv,
    ) -> bool {
        let mut due = {
            let mut state = self.state();
            let freed = state.dropped_pins.remove(shadow) || result.compacted;
            if !result.advanced && !freed {
                return false;
            }
            let commits = state.commits_since_gc.get(shadow).copied().unwrap_or(0)
                + u32::from(result.advanced);
            state.commits_since_gc.insert(shadow.to_owned(), commits);
            let owed = state.owed_collections.get(shadow).is_some_and(|failed| {
                f64::from(commits)
                    >= f64::from(GC_EVERY_COMMITS).min(2f64.powf(f64::from(*failed) - 1.0))
            });
            freed || owed || commits >= GC_EVERY_COMMITS
        };
        if !due {
            let counted = self
                .run_git(&["count-objects", "-v"], cwd, env, None, None)
                .await
                .unwrap_or_default();
            if !counted.is_empty() {
                let field = |name: &str| pure::count_field(&counted, name);
                let pack = field("size-pack");
                let mut state = self.state();
                let baseline = *state
                    .pack_baseline_kib
                    .entry(shadow.to_owned())
                    .or_insert(pack);
                let new_data = field("size") + (pack - baseline).max(0.0);
                due = field("count") >= GC_LOOSE_OBJECTS || new_data >= GC_NEW_DATA_KIB;
            }
        }
        if due {
            let mut state = self.state();
            state.commits_since_gc.insert(shadow.to_owned(), 0);
            if !state.baseline_before_collection.contains_key(shadow) {
                let baseline = state.pack_baseline_kib.get(shadow).copied();
                state
                    .baseline_before_collection
                    .insert(shadow.to_owned(), baseline);
            }
            state.pack_baseline_kib.remove(shadow);
        }
        due
    }

    /// `collectObsolete`: prunes what was unreachable when it started and nothing newer, so a
    /// collection this process no longer waits for can never prune what a later git is writing.
    async fn collect_obsolete(
        self: &Arc<Self>,
        shadow: &str,
        cwd: &str,
        env: &GitEnv,
        stop: &StopSignal,
    ) {
        let signal = Some(stop);
        let marker = join(&[shadow, ".git", COLLECTING]);
        let before = (now_ms() / 1000.0).floor() as u64;
        let prune = format!("--prune={before}");
        let collect = async || -> Result<(), Failure> {
            self.run_git(
                &["reflog", "expire", "--expire=now", "--all"],
                cwd,
                env,
                signal,
                None,
            )
            .await?;
            throw_if_aborted(signal)?;
            self.run_git(&["gc", &prune, "--quiet"], cwd, env, signal, None)
                .await?;
            Ok(())
        };
        let collected: Result<(), Failure> = async {
            fs::write_file(&marker, before.to_string().as_bytes(), Some(0o600))?;
            // Once more, without whatever lock a git stopped by force left behind; a git that ran out of time is not tried again.
            if let Err(failure) = collect().await {
                if failure.timeout || stop.aborted() {
                    return Err(failure);
                }
                self.clear_stale_locks(shadow, 0.0).await?;
                throw_if_aborted(signal)?;
                collect().await?;
            }
            Ok(())
        }
        .await;
        match collected {
            Ok(()) => {
                let mut state = self.state();
                state.owed_collections.remove(shadow);
                state.baseline_before_collection.remove(shadow);
            }
            Err(_) if stop.aborted() => {
                self.state()
                    .pending_collections
                    .entry(shadow.to_owned())
                    .or_insert_with(|| PendingCollection {
                        worktree: cwd.to_owned(),
                        env: env.clone(),
                    });
            }
            Err(failure) => {
                {
                    // Still owed: a later snapshot queues it again, and the growth it was due for still counts.
                    let mut state = self.state();
                    *state.owed_collections.entry(shadow.to_owned()).or_insert(0) += 1;
                    let baseline = state.baseline_before_collection.remove(shadow).flatten();
                    if let Some(baseline) = baseline {
                        state
                            .pack_baseline_kib
                            .entry(shadow.to_owned())
                            .or_insert(baseline);
                    }
                }
                self.warn(&format!(
                    "checkpoint cleanup deferred; the latest snapshot is preserved: {}",
                    failure.message
                ));
            }
        }
        let _ = fs::rm_force(&marker);
    }

    /// What `snapshot` queues in the shadow's chain, with what it does once that has run.
    #[allow(clippy::too_many_arguments)]
    async fn snapshot_queued(
        self: Arc<Self>,
        mut ticket: Ticket,
        bot_id: String,
        worktree: String,
        shadow: String,
        mut env: GitEnv,
        label: String,
        pin: Option<String>,
        signal: Option<StopSignal>,
    ) -> Option<String> {
        let signal = signal.as_ref();
        ticket.turn().await;
        let run: Result<Option<String>, Failure> = async {
            // A read-ahead this snapshot waited behind may have found the folder too big: the turn takes that answer.
            if self.state().disabled_folders.contains(&shadow) {
                return Ok(None);
            }
            let first = self
                .capture(&worktree, &mut env, &shadow, &label, pin.as_deref(), signal)
                .await;
            let result = match first {
                Ok(result) => result,
                Err(failure) if failure.timeout || stop::aborted(signal) => return Err(failure),
                Err(_) => {
                    // Once more, without whatever lock a git stopped by force left behind.
                    self.clear_stale_locks(&shadow, 0.0).await?;
                    self.capture(&worktree, &mut env, &shadow, &label, pin.as_deref(), signal)
                        .await?
                }
            };
            let Some((hash, flags)) = result else {
                return Ok(None);
            };
            // Counted behind this snapshot, off the turn's path, and held for the turn's settled diff: GC never eats into the digest's capture window.
            let mut counting = self.enqueue(&shadow);
            let (inner, folder, held_env, counted) =
                (self.clone(), worktree.clone(), env.clone(), shadow.clone());
            tokio::spawn(async move {
                counting.turn().await;
                if inner
                    .collection_due(&counted, flags, &folder, &held_env)
                    .await
                {
                    inner.state().pending_collections.insert(
                        counted,
                        PendingCollection {
                            worktree: folder,
                            env: held_env,
                        },
                    );
                }
                drop(counting);
            });
            Ok(Some(hash))
        }
        .await;
        let hash = match run {
            Ok(hash) => {
                if hash.is_some() {
                    let mut state = self.state();
                    state.failed_in_a_row.remove(&shadow);
                    if let Some(pin) = pin {
                        state
                            .held_pins
                            .entry(shadow.clone())
                            .or_default()
                            .insert(pin);
                    }
                }
                hash
            }
            Err(failure) => {
                if !stop::aborted(signal) {
                    if failure.timeout {
                        self.disable_folder(&shadow, &bot_id, &worktree, &failure.message);
                    } else {
                        self.snapshot_failed(&shadow, &bot_id, &worktree, &failure.message);
                    }
                }
                None
            }
        };
        drop(ticket);
        hash
    }

    /// `capture` of `snapshot`.
    async fn capture(
        self: &Arc<Self>,
        worktree: &str,
        env: &mut GitEnv,
        shadow: &str,
        label: &str,
        pin: Option<&str>,
        signal: Option<&StopSignal>,
    ) -> Result<Option<(String, CommitFlags)>, Failure> {
        let prepared = self.prepare(worktree, env, shadow, signal).await?;
        self.commit_all(worktree, env, shadow, &prepared, label, pin, signal)
            .await
    }

    /// What `prime` queues in the shadow's chain.
    async fn prime_queued(
        self: Arc<Self>,
        mut ticket: Ticket,
        bot_id: String,
        worktree: String,
        shadow: String,
        mut env: GitEnv,
        signal: Option<StopSignal>,
    ) -> bool {
        let signal = signal.as_ref();
        ticket.turn().await;
        let run: Result<(), Failure> = async {
            let prepared = self.prepare(&worktree, &mut env, &shadow, signal).await?;
            self.stage_work_tree(&worktree, &env, &prepared, signal)
                .await?;
            self.run_git(&["write-tree"], &worktree, &env, signal, None)
                .await?;
            Ok(())
        }
        .await;
        let primed = match run {
            Ok(()) => true,
            Err(failure) => {
                Self::drop_index_lock(&env);
                // Too big to read in the time a turn would give it: the turn must not wait that long again.
                if failure.timeout && !stop::aborted(signal) {
                    self.disable_folder(&shadow, &bot_id, &worktree, &failure.message);
                }
                false
            }
        };
        drop(ticket);
        primed
    }

    /// The part of `release` before its queue: `Ok(None)` when there is nothing to release.
    #[allow(clippy::type_complexity)]
    fn release_start(
        self: &Arc<Self>,
        bot_id: &str,
        cwd: &str,
        pin: &str,
    ) -> Result<Option<JoinHandle<Result<(), Failure>>>, Failure> {
        let requested = resolve(&[cwd]);
        let worktree =
            realpath_js(&requested).map_err(|err| fs::node_error(&err, "lstat", &requested))?;
        // Not in the original: see `pure::plain_bot_id`.
        if !pure::plain_bot_id(bot_id) {
            return Ok(None);
        }
        let shadow = pure::shadow_dir(&self.checkpoints_dir, bot_id, &worktree);
        if !fs::exists(&join(&[&shadow, ".git", "HEAD"])) {
            return Ok(None);
        }
        let env = self.git_env(&shadow, &worktree);
        let (held, mut ticket) = {
            let mut state = self.state();
            let held = state
                .held_pins
                .get_mut(&shadow)
                .is_some_and(|pins| pins.remove(pin));
            (held, Self::enqueue_in(&mut state, &shadow))
        };
        let (inner, pin) = (self.clone(), pin.to_owned());
        Ok(Some(tokio::spawn(async move {
            ticket.turn().await;
            let reference = live_ref(&pin);
            let unpin = || {
                inner.run_git(
                    &["update-ref", "-d", &reference],
                    &worktree,
                    &env,
                    None,
                    None,
                )
            };
            let released = match unpin().await {
                Ok(_) => Ok(()),
                Err(_) => match inner.clear_stale_locks(&shadow, 0.0).await {
                    Ok(()) => unpin().await.map(|_| ()),
                    Err(failure) => Err(failure),
                },
            };
            // A turn that ended without a settled diff: the collection its snapshot held runs now.
            if released.is_ok() && held {
                inner.release_collection(&shadow);
            }
            drop(ticket);
            released
        })))
    }

    /// What `diffWorkingTree` queues in the shadow's chain.
    #[allow(clippy::too_many_arguments)]
    async fn diff_queued(
        self: Arc<Self>,
        mut ticket: Ticket,
        bot_id: String,
        worktree: String,
        shadow: String,
        mut env: GitEnv,
        from_hash: String,
        signal: Option<StopSignal>,
    ) -> Option<CheckpointDiff> {
        let signal = signal.as_ref();
        ticket.turn().await;
        let run: Result<CheckpointDiff, Failure> = async {
            let staged: Result<(), Failure> = async {
                let prepared = self.prepare(&worktree, &mut env, &shadow, signal).await?;
                self.stage_work_tree(&worktree, &env, &prepared, signal)
                    .await
            }
            .await;
            if let Err(failure) = staged {
                Self::drop_index_lock(&env);
                return Err(failure);
            }
            let out = self
                .run_git(
                    &[
                        "diff",
                        "--cached",
                        "--name-status",
                        "--no-renames",
                        "-z",
                        &from_hash,
                    ],
                    &worktree,
                    &env,
                    signal,
                    None,
                )
                .await?;
            Ok(pure::parse_diff(&out))
        }
        .await;
        let diff = match run {
            Ok(diff) => Some(diff),
            Err(failure) => {
                if failure.timeout && !stop::aborted(signal) {
                    self.disable_folder(&shadow, &bot_id, &worktree, &failure.message);
                }
                None
            }
        };
        drop(ticket);
        diff
    }
}
