//! The move freeze (`server/move-freeze.ts`, feature F47): this computer's copy once the person's
//! bots moved to another home. A frozen server admits no turns, runs no schedules and answers every
//! change but the move's own with one sentence. Nothing here is wired into the routes or the turn:
//! `server/routes/move-freeze.ts` and `server/index.ts` are the callers, named on each function.
//!
//! # State
//!
//! One file, `<data dir>/moved.json`, and three values in memory (`frozen`, the Cloud's address,
//! the place's name) read from it once, when the server starts.
//!
//! - Written only by [`MoveFreeze::freeze`], through [`crate::store::write_atomic`] (temp file
//!   `moved.json.<pid>.<uuid>.tmp`, mode `0600`, fsync, rename), as one line with no line break at
//!   its end: `{"v":1,"at":<now, ms>,"cloud":"<address>","place":"<name>"}`. The keys are in that
//!   order; `cloud` and `place` are left out when they are null or empty. A rename replaces
//!   whatever the name was, a link included (the link's target is not written).
//! - Read by [`MoveFreeze::new`]: the server is frozen when the path exists (a link is followed, so
//!   one that points at nothing is no marker; a folder is a marker). `cloud` and `place` are the
//!   top-level strings of those names when the bytes, read as UTF-8 with U+FFFD for each bad
//!   sequence, are JSON; anything else (no JSON, a byte order mark, another type, a folder, a file
//!   that cannot be read) is null for both, and the server is frozen all the same.
//! - Deleted only by [`MoveFreeze::unfreeze`] (the name itself: a link goes, its target stays; a
//!   folder is an error and the server stays frozen).
//! - [`MoveFreeze::forget`] asks the disk again whether the marker exists (not the value in memory)
//!   and then deletes every entry of the data directory whose name is not in [`DEVICE_STATE`] and
//!   does not begin with `openmausbot-server.lease.`. A link is unlinked, never followed.
//!
//! A server started as an ended Cloud (`export_only`) is frozen whatever the disk says, reads no
//! marker, writes none, and is never lifted or forgotten.
//!
//! # Limits
//!
//! None of its own: the route bounds `cloud` (a URL of at most 300 characters) and `place` (1 to 120
//! characters after trimming) before [`MoveFreeze::freeze`] is called.
//!
//! # Refusals (the original's words)
//!
//! - `This bot lives on My Cloud now.` ([`MOVED_REFUSAL`]): frozen by a move with no place named
//!   (null or empty).
//! - `This bot lives on <place> now.`: frozen by a move to a server of the person's own.
//! - `My Cloud has ended. It is open only so you can take your things home.` ([`ENDED_REFUSAL`]): an
//!   ended Cloud.
//! - [`phone_moved_refusal`]: `This computer's bots moved to <place>. Open <place> from your phone
//!   instead.`, or without a place `This computer's bots moved to My Cloud. Open This Mac in the
//!   app on this computer to use it from your phone, or open My Cloud.` (`This PC` on every platform
//!   but `darwin`).
//! - [`MoveFreeze::assert_turns`] gives the sentence with status `409` and code `moved`.
//! - [`MoveFreeze::refuses`] gives the sentence for every method but `GET`, `HEAD` and `OPTIONS`
//!   (compared after JavaScript's `toUpperCase`) on every path that does not begin with one of
//!   [`STILL_CHANGES`]; frozen by a move (never an ended Cloud) it also lets
//!   `POST /api/desktop/shared-computer-control` through.
//! - Two log lines, to the sink given with [`MoveFreeze::warn_to`] (standard error otherwise):
//!   `move freeze: could not <start|stop> a schedule (<why>)` and, from
//!   [`switch_automations_off`], `move freeze: could not switch <kind> <id> off (<why>)`.
//!
//! # Not the original's, said here
//!
//! - A string holding half a surrogate pair cannot be held in Rust: the original writes it as a
//!   `\udXXX` escape and reads it back as it was, this port reads such an escape as U+FFFD (the
//!   crate's rule, `js_text::json_parse`) and can never be given one to write.
//! - What the file system says when a write or a delete fails is this platform's words; the
//!   original's message names a random temp file. Both are compared only as "it failed".
//! - `renameWithRetry` tries a refused rename again for about 155 ms (for Windows); this does not.
//! - `timeBlocking("saves", ..)`, the original's own measure of how long a save held the event
//!   loop, is not kept.
//! - A schedule's `start`/`stop` and an automation's switch answer `Result<_, String>` here where
//!   the original catches what they throw: the `Err` is the thrown error's `message`.
//! - `switchAutomationsOff` awaits each switch; here each is a plain call, in the same order.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::store::write_atomic;

/// `MOVED_REFUSAL`. Read only inside `server/move-freeze.ts` (line 18).
pub const MOVED_REFUSAL: &str = "This bot lives on My Cloud now.";
/// `ENDED_REFUSAL`. Read only inside `server/move-freeze.ts` (line 83).
pub const ENDED_REFUSAL: &str =
    "My Cloud has ended. It is open only so you can take your things home.";
/// `HOME_SCREEN`: the one page a frozen copy serves. Read only inside `server/move-freeze.ts`
/// (lines 100 and 101); `electron/home-window.mjs:20` keeps its own copy of the path.
pub const HOME_SCREEN: &str = "/home";
/// `RAIL_PAGE`: the desktop window's rail of places. Read only inside `server/move-freeze.ts`
/// (line 100).
pub const RAIL_PAGE: &str = "/rail";

/// `STILL_CHANGES`: what a frozen server still changes, as the beginnings of the paths.
pub const STILL_CHANGES: [&str; 7] = [
    "/api/move/",
    "/api/cloud-send/",
    "/api/auth/",
    "/api/workspace-backup/",
    "/api/cloud/",
    "/api/sync/",
    "/api/shared-computers/",
];

/// `DEVICE_STATE`: what a frozen copy keeps once its workspace is deleted.
pub const DEVICE_STATE: [&str; 13] = [
    "moved.json",
    "environment-id",
    "sync",
    "tools",
    "cache",
    ".cache",
    "tmp",
    ".tmp",
    "dist-native",
    "tunnel-runtime",
    ".openmausbot-server-child",
    "openmausbot-server.lease",
    "engine-runs",
];

const MARKER: &str = "moved.json";
const LEASE_PREFIX: &str = "openmausbot-server.lease.";
const LENT_SCREEN: &str = "/api/desktop/shared-computer-control";

/// `kept(name)`.
fn kept(name: &str) -> bool {
    DEVICE_STATE.contains(&name) || name.starts_with(LEASE_PREFIX)
}

/// `movedRefusal(place)`: an empty name is no name. Called only inside `server/move-freeze.ts`
/// (line 83).
pub fn moved_refusal(place: Option<&str>) -> String {
    match place {
        Some(place) if !place.is_empty() => format!("This bot lives on {place} now."),
        _ => MOVED_REFUSAL.to_owned(),
    }
}

/// `phoneMovedRefusal(place, platform)`: `platform` is Node's `process.platform` (`darwin`,
/// `win32`, `linux`, ..). Called at `server/routes/move-freeze.ts:32`.
pub fn phone_moved_refusal(place: Option<&str>, platform: &str) -> String {
    match place {
        Some(place) if !place.is_empty() => {
            format!("This computer's bots moved to {place}. Open {place} from your phone instead.")
        }
        _ => format!(
            "This computer's bots moved to My Cloud. Open {} in the app on this computer to use it from your phone, or open My Cloud.",
            if platform == "darwin" {
                "This Mac"
            } else {
                "This PC"
            }
        ),
    }
}

/// `FILE = /\.[A-Za-z0-9]+$/u`: the path ends in a dot and one or more ASCII letters or digits.
fn names_a_file(path: &str) -> bool {
    let stem = path.trim_end_matches(|c: char| c.is_ascii_alphanumeric());
    stem.len() < path.len() && stem.ends_with('.')
}

/// What [`MoveFreeze::assert_turns`] throws in the original: `Error(message)` with `status` and
/// `code`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub message: String,
    /// Always `409`.
    pub status: u16,
    /// Always `moved`.
    pub code: &'static str,
}

type Step = Box<dyn FnMut() -> Result<(), String> + Send>;
type Warn = Box<dyn FnMut(&str) + Send>;

/// `createMoveFreeze({ dataDir, exportOnly })` (`server/index.ts:667`).
pub struct MoveFreeze {
    data_dir: PathBuf,
    file: PathBuf,
    export_only: bool,
    frozen: bool,
    moved_to: Option<String>,
    place: Option<String>,
    held: Vec<(Step, Step)>,
    warn: Warn,
}

/// `named(field)`: the marker's top-level string of that name, or none.
fn named(file: &Path, field: &str) -> Option<String> {
    let bytes = std::fs::read(file).ok()?;
    match crate::js_text::json_parse(&String::from_utf8_lossy(&bytes))? {
        Value::Object(map) => map.get(field)?.as_str().map(str::to_owned),
        _ => None,
    }
}

impl MoveFreeze {
    /// Reads the marker: `export_only` is the original's
    /// `OMB_CLOUD_ROLE in (home, team) && OMB_CLOUD_EXPORT_ONLY === "1"` (`server/index.ts:667`).
    pub fn new(data_dir: &Path, export_only: bool) -> Self {
        let file = data_dir.join(MARKER);
        let frozen = export_only || file.exists();
        let read = frozen && !export_only;
        Self {
            data_dir: data_dir.to_owned(),
            moved_to: read.then(|| named(&file, "cloud")).flatten(),
            place: read.then(|| named(&file, "place")).flatten(),
            file,
            export_only,
            frozen,
            held: Vec::new(),
            warn: Box::new(|line| eprintln!("{line}")),
        }
    }

    /// Where the two log lines go instead of standard error (the original's `console.warn`).
    pub fn warn_to(&mut self, sink: impl FnMut(&str) + Send + 'static) {
        self.warn = Box::new(sink);
    }

    /// `frozen()`. `server/index.ts:5549, 8755, 9510, 11929, 11967, 11974, 14402`;
    /// `server/routes/move-freeze.ts:30, 47, 52`.
    pub fn frozen(&self) -> bool {
        self.frozen
    }

    /// `cloud()`: the Cloud this computer's bots moved to, as the freeze named it.
    /// `server/routes/move-freeze.ts:46`.
    pub fn cloud(&self) -> Option<&str> {
        self.moved_to.as_deref()
    }

    /// `place()`: the server of the person's own, by the name they know it by; none for My Cloud.
    /// `server/routes/move-freeze.ts:31, 46`.
    pub fn place(&self) -> Option<&str> {
        self.place.as_deref()
    }

    /// `refusal()`: why a frozen server refuses, or none when it is not frozen.
    /// `server/index.ts:9511`; `server/routes/move-freeze.ts:62, 67`.
    pub fn refusal(&self) -> Option<String> {
        self.frozen.then(|| {
            if self.export_only {
                ENDED_REFUSAL.to_owned()
            } else {
                moved_refusal(self.place())
            }
        })
    }

    /// `screen(path)`: where a page of a frozen copy goes instead ([`HOME_SCREEN`]), or none when
    /// the path is served as it is. `server/index.ts:12453`.
    pub fn screen(&self, path: &str) -> Option<&'static str> {
        if !self.frozen
            || self.export_only
            || path == HOME_SCREEN
            || path == RAIL_PAGE
            || names_a_file(path)
        {
            None
        } else {
            Some(HOME_SCREEN)
        }
    }

    /// `hold(start, stop)`: starts it now unless this server is frozen; a freeze stops it, and
    /// lifting the freeze starts it again. An error of that first start is the caller's (the
    /// original lets it be thrown) and the pair stays held.
    /// `server/index.ts:2808, 15069, 15145, 15157, 15159`.
    pub fn hold(
        &mut self,
        start: impl FnMut() -> Result<(), String> + Send + 'static,
        stop: impl FnMut() -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        self.held.push((Box::new(start), Box::new(stop)));
        if self.frozen {
            return Ok(());
        }
        match self.held.last_mut() {
            Some((start, _)) => start(),
            None => Ok(()),
        }
    }

    /// `assertTurns()`. `server/index.ts:7466, 9370, 9385`.
    pub fn assert_turns(&self) -> Result<(), Moved> {
        match self.refusal() {
            // An empty sentence would be no refusal to the original; there is none.
            Some(message) if !message.is_empty() => Err(Moved {
                message,
                status: 409,
                code: "moved",
            }),
            _ => Ok(()),
        }
    }

    /// `refuses(method, path)`: why a frozen server refuses this request, or none when it takes
    /// it. `server/routes/move-freeze.ts:71`.
    pub fn refuses(&self, method: &str, path: &str) -> Option<String> {
        if !self.frozen {
            return None;
        }
        let method = method.to_uppercase();
        if !self.export_only && method == "POST" && path == LENT_SCREEN {
            return None;
        }
        if matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS")
            || STILL_CHANGES.iter().any(|begin| path.starts_with(begin))
        {
            return None;
        }
        self.refusal()
    }

    /// `each(step)`: every held schedule in the order it was held; one that fails is logged and
    /// the rest go on.
    fn each(&mut self, start: bool) {
        for (begin, end) in &mut self.held {
            if let Err(why) = if start { begin() } else { end() } {
                (self.warn)(&format!(
                    "move freeze: could not {} a schedule ({why})",
                    if start { "start" } else { "stop" }
                ));
            }
        }
    }

    /// `freeze(cloud, named)`: writes the marker and stops what is held. Nothing happens when the
    /// server is frozen already. `now_ms` is the original's `Date.now()`. A marker that cannot be
    /// written is an error and nothing is frozen or stopped.
    /// `server/routes/move-freeze.ts:55`.
    pub fn freeze(
        &mut self,
        cloud: Option<&str>,
        named: Option<&str>,
        now_ms: i64,
    ) -> Result<(), String> {
        if self.frozen {
            return Ok(());
        }
        let mut marker = Map::new();
        marker.insert("v".into(), json!(1));
        marker.insert("at".into(), json!(now_ms));
        if let Some(cloud) = cloud.filter(|cloud| !cloud.is_empty()) {
            marker.insert("cloud".into(), json!(cloud));
        }
        if let Some(named) = named.filter(|named| !named.is_empty()) {
            marker.insert("place".into(), json!(named));
        }
        write_atomic(
            &self.file,
            &crate::js::stringify_raw(&Value::Object(marker)),
        )?;
        self.frozen = true;
        self.moved_to = cloud.map(str::to_owned);
        self.place = named.map(str::to_owned);
        self.each(false);
        Ok(())
    }

    /// `forget()`: deletes this computer's copy of the workspace, credentials included; only a
    /// computer whose marker is on the disk right now ever does, and never an ended Cloud. False
    /// when nothing was deleted for that reason. The first entry that cannot be deleted is an
    /// error, and what was deleted before it stays deleted.
    /// `server/routes/move-freeze.ts:37`.
    pub fn forget(&self) -> std::io::Result<bool> {
        if self.export_only || !self.file.exists() {
            return Ok(false);
        }
        for entry in std::fs::read_dir(&self.data_dir)? {
            let entry = entry?;
            // The original reads names as UTF-8; one that is not becomes a name with U+FFFD in it,
            // which names no entry, and deleting nothing is no error there (`force`).
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !kept(&name) {
                remove_whole(&self.data_dir.join(name))?;
            }
        }
        Ok(true)
    }

    /// `lifts()`: false for a server that may never be lifted, a Cloud that ended.
    /// `server/routes/move-freeze.ts:30, 62`.
    pub fn lifts(&self) -> bool {
        !self.export_only
    }

    /// `unfreeze()`: deletes the marker and starts what is held. False when this server may never
    /// be lifted; true when it is not frozen (now, or already). A marker that cannot be deleted is
    /// an error and the server stays frozen. `server/routes/move-freeze.ts:67`.
    pub fn unfreeze(&mut self) -> std::io::Result<bool> {
        if self.export_only {
            return Ok(false);
        }
        if !self.frozen {
            return Ok(true);
        }
        match std::fs::remove_file(&self.file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        self.frozen = false;
        self.moved_to = None;
        self.place = None;
        self.each(true);
        Ok(true)
    }
}

/// `rmSync(path, { recursive: true, force: true })`: a folder with all that is in it, a file, or a
/// link (the link itself, never what it points at); nothing there is no error.
pub(crate) fn remove_whole(path: &Path) -> std::io::Result<()> {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// One automation as [`switch_automations_off`] sees it. `on` is the original's `enabled` for a
/// routine, a webhook and an app event, and `nextRunAt !== null` for a calendar call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    pub id: String,
    pub on: bool,
}

/// One wait of a bot, as `WaitManager.all()` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub id: String,
    pub bot_id: String,
}

/// `MoveAutomations`: this computer's automations. Each list is none when that manager does not
/// exist (the original's accessor answers null). An `Err` is the `message` of what the original's
/// call throws.
pub trait MoveAutomations {
    /// `routines()?.listRoutines()`.
    fn routines(&mut self) -> Option<Vec<Switch>>;
    /// `routines().update(id, { enabled: false })`.
    fn routine_off(&mut self, id: &str) -> Result<(), String>;
    /// `calls()?.list()`.
    fn calls(&mut self) -> Option<Vec<Switch>>;
    /// `calls().switchOff(id)`.
    fn call_off(&mut self, id: &str) -> Result<(), String>;
    /// `webhooks()?.list()`.
    fn webhooks(&mut self) -> Option<Vec<Switch>>;
    /// `webhooks().update(id, { enabled: false })`.
    fn webhook_off(&mut self, id: &str) -> Result<(), String>;
    /// `appEvents()?.list()`.
    fn app_events(&mut self) -> Option<Vec<Switch>>;
    /// `appEvents().update(id, { enabled: false })`.
    fn app_event_off(&mut self, id: &str) -> Result<(), String>;
    /// `waits()?.all()`.
    fn waits(&mut self) -> Option<Vec<Waiting>>;
    /// `waits().cancel(id, botId)`: false when the wait had already ended.
    fn cancel_wait(&mut self, id: &str, bot_id: &str) -> Result<bool, String>;
}

/// `switchAutomationsOff(automations, only)`: switches off every automation that is on, or only
/// those named by key (`routine:<id>`, `call:<id>`, `webhook:<id>`, `app-event:<id>`,
/// `wait:<id>`); a wait is cancelled. One that cannot be switched off is a line to `warn`, never a
/// reason to stop. The keys of those switched off, in the order they were.
/// `server/index.ts:9375`; `server/cloud-send-arrived.ts:124`.
pub fn switch_automations_off(
    automations: &mut dyn MoveAutomations,
    only: Option<&HashSet<String>>,
    warn: &mut dyn FnMut(&str),
) -> Vec<String> {
    let mut done = Vec::new();
    let mut off = |kind: &str, id: &str, work: &mut dyn FnMut() -> Result<(), String>| {
        let key = format!("{kind}:{id}");
        if only.is_some_and(|only| !only.contains(&key)) {
            return;
        }
        match work() {
            Ok(()) => done.push(key),
            Err(why) => warn(&format!(
                "move freeze: could not switch {kind} {id} off ({why})"
            )),
        }
    };
    for routine in automations.routines().unwrap_or_default() {
        if routine.on {
            off("routine", &routine.id, &mut || {
                automations.routine_off(&routine.id)
            });
        }
    }
    for call in automations.calls().unwrap_or_default() {
        if call.on {
            off("call", &call.id, &mut || automations.call_off(&call.id));
        }
    }
    for webhook in automations.webhooks().unwrap_or_default() {
        if webhook.on {
            off("webhook", &webhook.id, &mut || {
                automations.webhook_off(&webhook.id)
            });
        }
    }
    for trigger in automations.app_events().unwrap_or_default() {
        if trigger.on {
            off("app-event", &trigger.id, &mut || {
                automations.app_event_off(&trigger.id)
            });
        }
    }
    for wait in automations.waits().unwrap_or_default() {
        off(
            "wait",
            &wait.id,
            &mut || match automations.cancel_wait(&wait.id, &wait.bot_id)? {
                true => Ok(()),
                false => Err("it already ended".to_owned()),
            },
        );
    }
    done
}

#[cfg(test)]
mod tests;
