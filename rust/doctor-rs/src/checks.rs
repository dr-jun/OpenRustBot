//! The nine checks (`server/doctor/checks/*.ts`), each with the original's words. A check never changes
//! anything; its fix, when it has one, changes only what cannot lose data, after the backup has its copy.

use std::collections::HashSet;

use data_dir_lease_rs::LeaseState;
use data_dir_lease_rs::path::join;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::backup::DoctorBackup;
use crate::files::{
    LeftoverTemp, RegistryState, leftover_temps, mtime_ms, read_text, registry_state, slice_units,
};
use crate::types::{Check, Context, Damage, Detail, Finding, Loose, Mode, Verdict};

fn io<T>(result: std::io::Result<T>) -> Result<T, String> {
    result.map_err(|error| error.to_string())
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn exists(path: &str) -> bool {
    std::path::Path::new(path).exists()
}

// ---- data-format ---------------------------------------------------------------------------------

/// `DATA_FORMAT`: the format this version leaves the data folder in, and the newest it can read.
pub const DATA_FORMAT_WRITES: f64 = 1.0;
pub const DATA_FORMAT_READS: f64 = 2.0;
pub const DATA_FORMAT_FILE: &str = "data-format.json";

enum Marker {
    None,
    Unreadable,
    Format { format: f64, written_by: String },
}

/// `markerIn`.
fn marker_in(data_dir: &str) -> Marker {
    let text = match read_text(&join(&[data_dir, DATA_FORMAT_FILE])) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Marker::None,
        Err(_) => return Marker::Unreadable,
    };
    // A byte-order mark is what some editors put in front of JSON; the format behind it is still readable.
    let Ok(marker) = serde_json::from_str::<Value>(text.strip_prefix('\u{feff}').unwrap_or(&text))
    else {
        return Marker::Unreadable;
    };
    match marker.get("format").and_then(Value::as_f64) {
        Some(format) if format.fract() == 0.0 && format >= 1.0 => Marker::Format {
            format,
            written_by: marker
                .get("writtenBy")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
        },
        _ => Marker::Unreadable,
    }
}

/// The original's one line for data a newer version wrote, in a format this version cannot read.
fn newer_data(data_dir: &str, version: &str, written_by: &str) -> String {
    format!(
        "OpenMausBot startup failed: the data in {data_dir} was written by a newer OpenMausBot ({written_by}), in a format this version ({version}) cannot read. Nothing was changed. Install OpenMausBot {written_by} or newer, or put back the copy of the data taken before that update."
    )
}

/// `checkDataFormat(dataDir, version)` (`server/data-format.ts`): `Err`, having changed nothing, when a
/// newer version left the data in a format this one does not read. Asked before anything in the folder
/// is created, migrated or locked.
pub fn check_data_format(data_dir: &str, version: &str) -> Result<(), String> {
    match marker_in(data_dir) {
        Marker::Format { format, written_by } if format > DATA_FORMAT_READS => {
            Err(newer_data(data_dir, version, &written_by))
        }
        _ => Ok(()),
    }
}

/// `stampDataFormat(dataDir, version)`: records that this version has run on the folder. Never lowers a
/// marker; a folder without one, or with one that cannot be read, gets format 1. `Err` as
/// [`check_data_format`]: the server must not open the folder.
pub fn stamp_data_format(data_dir: &str, version: &str, now_ms: f64) -> Result<(), String> {
    match marker_in(data_dir) {
        Marker::Format { format, written_by } if format > DATA_FORMAT_READS => {
            return Err(newer_data(data_dir, version, &written_by));
        }
        Marker::Format { format, .. } if format >= DATA_FORMAT_WRITES => return Ok(()),
        Marker::Unreadable => eprintln!(
            "[data-format] {} cannot be read; taking the data as format 1, the only format any version has written.",
            join(&[data_dir, DATA_FORMAT_FILE])
        ),
        Marker::Format { .. } | Marker::None => {}
    }
    let file = join(&[data_dir, DATA_FORMAT_FILE]);
    let text = format!(
        "{{\n  \"format\": {DATA_FORMAT_WRITES},\n  \"writtenBy\": {},\n  \"writtenAt\": \"{}\"\n}}\n",
        serde_json::to_string(version).unwrap_or_default(),
        crate::files::iso(now_ms)
    );
    // The marker is optional for format 1: a write that fails is said, and the server starts without it.
    if let Err(error) = crate::start::write_atomic(&file, &text, None) {
        eprintln!("[data-format] could not write {file} ({error}); starting without it.");
    }
    Ok(())
}

/// A newer version's data in a format this one cannot read. Never fixed.
pub struct DataFormatCheck;

impl Check for DataFormatCheck {
    fn id(&self) -> &'static str {
        "data-format"
    }
    fn title(&self) -> &'static str {
        "Data format"
    }
    fn looks_at(&self) -> String {
        DATA_FORMAT_FILE.to_owned()
    }
    fn check(&self, ctx: &Context<'_>) -> Result<Finding, String> {
        match marker_in(ctx.data_dir) {
            Marker::None => Ok(Finding::ok("No marker: the data is in format 1.")),
            // `readDataFormat`: while this version writes nothing newer than format 1, a marker that cannot
            // be read is format 1, as every version before it takes it.
            Marker::Unreadable => {
                eprintln!(
                    "[data-format] {} cannot be read; taking the data as format 1, the only format any version has written.",
                    join(&[ctx.data_dir, DATA_FORMAT_FILE])
                );
                Ok(Finding::ok("No marker: the data is in format 1."))
            }
            Marker::Format { format, written_by } if format > DATA_FORMAT_READS => Ok(Finding::problem(format!(
                "The data was written by a newer OpenMausBot ({written_by}) in format {format}; this version ({}) reads up to format {DATA_FORMAT_READS}.",
                ctx.version
            ))
            .blocking()
            .instruction(format!(
                "Install OpenMausBot {written_by} or newer, or put back the copy of the data taken before that update (./update.sh --rollback). Nothing was changed."
            ))),
            Marker::Format { format, .. } => Ok(Finding::ok(format!("Format {format}, which this version reads."))),
        }
    }
}

// ---- lease ---------------------------------------------------------------------------------------

/// Which process may use the folder. A dead holder's lease is retired by taking the lease, which the
/// runner does before any other fix.
pub struct LeaseCheck;

impl Check for LeaseCheck {
    fn id(&self) -> &'static str {
        "lease"
    }
    fn title(&self) -> &'static str {
        "Data folder lease"
    }
    fn looks_at(&self) -> String {
        "openmausbot-server.lease".to_owned()
    }
    fn check(&self, ctx: &Context<'_>) -> Result<Finding, String> {
        if ctx.mode == Mode::Start {
            return Ok(Finding::ok("This server holds it."));
        }
        let holder = (ctx.describe_lease)(ctx.data_dir);
        let detail = Detail::Lease(holder.clone());
        let (pid, host) = holder
            .holder
            .as_ref()
            .map_or((0, String::new()), |held| (held.pid, held.host.clone()));
        Ok(match holder.state {
            LeaseState::None => Finding::ok("No server is using the data folder.").detail(detail),
            LeaseState::Alive => Finding::ok(format!("A server is using the data folder (process {pid}).")).detail(detail),
            LeaseState::Dead => Finding::problem(format!(
                "Process {pid}, which is no longer running, left its lease on the data folder."
            ))
            .fixable(true)
            .detail(detail),
            LeaseState::OtherMachine => Finding::problem(format!(
                "The lease names a process on another machine or container ({host}, process {pid})."
            ))
            .instruction(format!(
                "If no OpenMausBot runs there on this folder, stop this server and delete {}; it starts again without it.",
                holder.path
            ))
            .detail(detail),
            LeaseState::Invalid => Finding::problem("The lease record cannot be read.")
                .instruction(format!(
                    "If no OpenMausBot is running on this folder, delete {} and start the server again.",
                    holder.path
                ))
                .detail(detail),
        })
    }
}

// ---- folders -------------------------------------------------------------------------------------

/// `SERVER_FOLDERS`: the folders a server writes into from its first moment.
pub const SERVER_FOLDERS: [&str; 2] = ["events", "native"];

#[cfg(unix)]
fn writable(path: &str) -> bool {
    rustix::fs::access(path, rustix::fs::Access::WRITE_OK).is_ok()
}

#[cfg(not(unix))]
fn writable(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| !metadata.permissions().readonly())
}

pub struct FoldersCheck;

impl Check for FoldersCheck {
    fn id(&self) -> &'static str {
        "folders"
    }
    fn title(&self) -> &'static str {
        "Folders"
    }
    fn looks_at(&self) -> String {
        format!("the data folder, {}", SERVER_FOLDERS.join(", "))
    }
    fn check(&self, ctx: &Context<'_>) -> Result<Finding, String> {
        let dir = ctx.data_dir;
        let Ok(data) = std::fs::metadata(dir) else {
            return Ok(Finding::problem(format!("There is no data folder at {dir}."))
                .instruction("Check the path (--data-dir, or OMB_DATA_DIR). A server starting there makes a new, empty one."));
        };
        if !data.is_dir() {
            return Ok(Finding::problem(format!("{dir} is a file, not a folder."))
                .instruction("Move that file away, or point the server at its data folder."));
        }
        if !writable(dir) {
            return Ok(Finding::problem("This user cannot write to the data folder.").instruction(format!(
                "Give the user the server runs as the folder back (for example: chown -R <user> {dir})."
            )));
        }
        let mut not_folders = Vec::new();
        for name in SERVER_FOLDERS {
            let path = join(&[dir, name]);
            if exists(&path) && !io(std::fs::metadata(&path))?.is_dir() {
                not_folders.push(name);
            }
        }
        if !not_folders.is_empty() {
            let paths: Vec<String> = not_folders.iter().map(|name| join(&[dir, name])).collect();
            return Ok(Finding::problem(format!(
                "{} should be a folder, and is a file.",
                not_folders.join(", ")
            ))
            .instruction(format!(
                "Move {} out of the data folder, then start the server.",
                paths.join(", ")
            )));
        }
        let missing: Vec<String> = SERVER_FOLDERS
            .iter()
            .filter(|name| !exists(&join(&[dir, name])))
            .map(|name| (*name).to_owned())
            .collect();
        if !missing.is_empty() {
            return Ok(Finding::problem(format!(
                "Missing folder{}: {}.",
                plural(missing.len()),
                missing.join(", ")
            ))
            .fixable(true)
            .detail(Detail::Missing(missing)));
        }
        Ok(Finding::ok("All there."))
    }
    fn has_fix(&self) -> bool {
        true
    }
    fn fix(
        &self,
        ctx: &Context<'_>,
        finding: &Finding,
        backup: &mut DoctorBackup,
    ) -> Result<String, String> {
        let Detail::Missing(missing) = &finding.detail else {
            return Err("nothing to make".to_owned());
        };
        for name in missing {
            let path = join(&[ctx.data_dir, name]);
            io(std::fs::create_dir_all(&path))?;
            io(backup.note("folders", "folder made", &path, None))?;
        }
        Ok(format!("Made {}.", missing.join(", ")))
    }
}

// ---- registry ------------------------------------------------------------------------------------

/// `REGISTRY_FILES`.
pub const REGISTRY_FILES: [&str; 2] = ["bots.json", "groups.json"];

struct Unchecked {
    file: String,
    reason: String,
    copy: Option<LeftoverTemp>,
}

/// The newest whole save of `file` begun after `path` was last written: an older one would bring back a
/// list from before.
fn newest_copy(ctx: &Context<'_>, file: &str, path: &str) -> Option<LeftoverTemp> {
    let since = std::fs::metadata(path).map_or(f64::INFINITY, |metadata| mtime_ms(&metadata));
    let mut copies: Vec<LeftoverTemp> = leftover_temps(ctx, ctx.data_dir)
        .into_iter()
        .filter(|temp| {
            temp.of == file
                && temp.mtime_ms >= since
                && registry_state(&temp.path) == RegistryState::Ok
        })
        .collect();
    // Newest first; `sort` is stable, as JavaScript's is.
    copies.sort_by(|a, b| {
        b.mtime_ms
            .partial_cmp(&a.mtime_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    copies.into_iter().next()
}

fn registry_look(ctx: &Context<'_>) -> (Vec<Damage>, Vec<Unchecked>) {
    let (mut damaged, mut unchecked) = (Vec::new(), Vec::new());
    for file in REGISTRY_FILES {
        let path = join(&[ctx.data_dir, file]);
        match registry_state(&path) {
            RegistryState::Unreadable(reason) => unchecked.push(Unchecked {
                file: file.to_owned(),
                reason,
                copy: newest_copy(ctx, file, &path),
            }),
            RegistryState::Damaged => damaged.push(Damage {
                file: file.to_owned(),
                copy: newest_copy(ctx, file, &path),
                path,
            }),
            RegistryState::Missing | RegistryState::Ok => {}
        }
    }
    (damaged, unchecked)
}

/// `registryCopies`: the temp files the registry check would put in place of a damaged file, or of one
/// it could not read. While one is still chosen, the temp-file check leaves it where it is.
pub fn registry_copies(ctx: &Context<'_>) -> HashSet<String> {
    let (damaged, unchecked) = registry_look(ctx);
    damaged
        .into_iter()
        .filter_map(|damage| damage.copy)
        .chain(unchecked.into_iter().filter_map(|item| item.copy))
        .map(|copy| copy.path)
        .collect()
}

/// `bots.json` and `groups.json`: fixed only from a whole copy the server itself wrote after the damaged
/// file. Otherwise a copy of the damaged file goes into the backup, so a later save cannot take the last of it.
pub struct RegistryCheck;

impl Check for RegistryCheck {
    fn id(&self) -> &'static str {
        "registry"
    }
    fn title(&self) -> &'static str {
        "Bots and rooms"
    }
    fn looks_at(&self) -> String {
        REGISTRY_FILES.join(", ")
    }
    fn check(&self, ctx: &Context<'_>) -> Result<Finding, String> {
        let (damaged, unchecked) = registry_look(ctx);
        if damaged.is_empty() && unchecked.is_empty() {
            return Ok(Finding::ok("Both read as lists (or are not there yet)."));
        }
        let lost: Vec<&Damage> = damaged
            .iter()
            .filter(|damage| damage.copy.is_none())
            .collect();
        let names = |files: Vec<&str>| files.join(" and ");
        let mut instructions = Vec::new();
        if !lost.is_empty() {
            let what = if lost.iter().any(|damage| damage.file == "bots.json") {
                "bots"
            } else {
                "rooms"
            };
            instructions.push(format!(
                "Stop the server and put back {} from the copy taken before the last update (./update.sh --rollback) or from a workspace backup. Until then the server shows no {what}.",
                names(lost.iter().map(|damage| damage.file.as_str()).collect())
            ));
        }
        if !unchecked.is_empty() {
            instructions.push(format!(
                "Give the server's user {} back as a file it can read, then run openmausbot doctor --data again.",
                names(unchecked.iter().map(|item| item.file.as_str()).collect())
            ));
        }
        let mut summary: Vec<String> = damaged
            .iter()
            .map(|damage| {
                format!(
                    "{} is damaged (it does not read as a whole list){}.",
                    damage.file,
                    if damage.copy.is_some() {
                        ", and a whole copy from an interrupted save is there"
                    } else {
                        ""
                    }
                )
            })
            .collect();
        summary.extend(
            unchecked
                .iter()
                .map(|item| format!("Could not check {}: {}.", item.file, item.reason)),
        );
        let mut finding = Finding::problem(summary.join(" ")).fixable(lost.len() < damaged.len());
        finding.keep_copy = !lost.is_empty();
        if !instructions.is_empty() {
            finding.instruction = Some(instructions.join(" "));
        }
        Ok(finding.detail(Detail::Damaged(damaged)))
    }
    fn has_fix(&self) -> bool {
        true
    }
    fn fix(
        &self,
        _ctx: &Context<'_>,
        finding: &Finding,
        backup: &mut DoctorBackup,
    ) -> Result<String, String> {
        let Detail::Damaged(damaged) = &finding.detail else {
            return Err("nothing damaged".to_owned());
        };
        let mut done = Vec::new();
        for damage in damaged {
            let Some(copy) = &damage.copy else {
                // Not a repair: the damaged file stays, and its bytes are kept where a later save cannot reach them.
                io(backup.copy(
                    "registry",
                    &damage.path,
                    Some("kept: damaged, and no whole copy was found"),
                ))?;
                done.push(format!("kept a copy of the damaged {}", damage.file));
                continue;
            };
            // Both copied first, and then one rename puts the whole copy in place: at every step the live path
            // holds a file, and a step that fails leaves both where they were.
            io(backup.copy(
                "registry",
                &damage.path,
                Some("copied: damaged, then replaced"),
            ))?;
            io(backup.copy("registry", &copy.path, Some("the copy put in its place")))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&copy.path, std::fs::Permissions::from_mode(0o600));
            }
            io(std::fs::rename(&copy.path, &damage.path))?;
            done.push(format!(
                "put back {} from the save process {} did not finish",
                damage.file, copy.pid
            ));
        }
        Ok(format!("{}.", done.join("; ")))
    }
}

// ---- temp-files ----------------------------------------------------------------------------------

/// Temp files of saves that never finished: moved into the backup, never deleted. Only the data
/// folder's own top level is looked at.
pub struct TempFilesCheck;

impl Check for TempFilesCheck {
    fn id(&self) -> &'static str {
        "temp-files"
    }
    fn title(&self) -> &'static str {
        "Unfinished saves"
    }
    fn looks_at(&self) -> String {
        "<file>.<pid>.<id>.tmp in the data folder".to_owned()
    }
    fn check(&self, ctx: &Context<'_>) -> Result<Finding, String> {
        let keep = registry_copies(ctx);
        let temps: Vec<LeftoverTemp> = leftover_temps(ctx, ctx.data_dir)
            .into_iter()
            .filter(|temp| !keep.contains(&temp.path))
            .collect();
        if temps.is_empty() {
            return Ok(Finding::ok("None."));
        }
        let mut files: Vec<&str> = Vec::new();
        for temp in &temps {
            if !files.contains(&temp.of.as_str()) {
                files.push(&temp.of);
            }
        }
        let shown = files.iter().take(5).copied().collect::<Vec<_>>().join(", ");
        let summary = format!(
            "{} temp file{} left by save{} that did not finish ({shown}{}).",
            temps.len(),
            plural(temps.len()),
            plural(temps.len()),
            if files.len() > 5 { ", …" } else { "" }
        );
        Ok(Finding::problem(summary)
            .fixable(true)
            .detail(Detail::Paths(
                temps.into_iter().map(|temp| temp.path).collect(),
            )))
    }
    fn has_fix(&self) -> bool {
        true
    }
    fn fix(
        &self,
        _ctx: &Context<'_>,
        finding: &Finding,
        backup: &mut DoctorBackup,
    ) -> Result<String, String> {
        let Detail::Paths(paths) = &finding.detail else {
            return Err("nothing to move".to_owned());
        };
        for path in paths {
            io(backup.move_in("temp-files", path, None))?;
        }
        Ok(format!("Moved {} into the backup.", paths.len()))
    }
}

// ---- engine-runs ---------------------------------------------------------------------------------

/// `ENGINE_RUNS_DIR`.
pub const ENGINE_RUNS_DIR: &str = "engine-runs";

fn is_run_tag(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A `server.json` that names its server's process.
fn names_a_server(file: &str) -> bool {
    read_text(file)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|record| record.get("pid").and_then(Value::as_f64))
        .is_some_and(|pid| pid.fract() == 0.0 && pid > 0.0)
}

/// `engine-runs/<tag>/`: a run whose `server.json` cannot be read is never swept; when it also names no
/// process, nothing in it can ever be stopped, and it is moved into the backup.
pub struct EngineRunsCheck;

impl Check for EngineRunsCheck {
    fn id(&self) -> &'static str {
        "engine-runs"
    }
    fn title(&self) -> &'static str {
        "Engine-run records"
    }
    fn looks_at(&self) -> String {
        format!("{ENGINE_RUNS_DIR}/")
    }
    fn check(&self, ctx: &Context<'_>) -> Result<Finding, String> {
        let root = join(&[ctx.data_dir, ENGINE_RUNS_DIR]);
        let Ok(entries) = std::fs::read_dir(&root) else {
            return Ok(Finding::ok("None."));
        };
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        names.sort();
        let mut orphaned = Vec::new();
        let mut unknown = 0;
        for name in &names {
            if !is_run_tag(name) || ctx.own_engine_run == Some(name.as_str()) {
                continue;
            }
            let dir = join(&[&root, name]);
            if !std::fs::metadata(&dir).is_ok_and(|metadata| metadata.is_dir()) {
                continue;
            }
            if exists(&join(&[&dir, "clean"])) || names_a_server(&join(&[&dir, "server.json"])) {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&dir) else {
                continue;
            };
            // `^\d+\.json$`: a process the run started.
            let leaders = files
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|file| {
                    file.strip_suffix(".json").is_some_and(|stem| {
                        !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit())
                    })
                })
                .count();
            if leaders > 0 {
                unknown += 1;
            } else {
                orphaned.push(dir);
            }
        }
        if orphaned.is_empty() && unknown == 0 {
            return Ok(Finding::ok(format!(
                "{} run record{}, each with its server.",
                names.len(),
                plural(names.len())
            )));
        }
        let mut summary = Vec::new();
        if !orphaned.is_empty() {
            summary.push(format!(
                "{} run record{} without a server and without a process to stop.",
                orphaned.len(),
                plural(orphaned.len())
            ));
        }
        if unknown > 0 {
            summary.push(format!(
                "{unknown} run record{} name processes, but not the server that started them.",
                plural(unknown)
            ));
        }
        let mut finding = Finding::problem(summary.join(" ")).fixable(!orphaned.is_empty());
        if unknown > 0 {
            finding.instruction = Some(format!(
                "Engines those runs started may still be running. Stop any you do not recognise (ps -ef), then delete those folders in {root}."
            ));
        }
        Ok(finding.detail(Detail::Paths(orphaned)))
    }
    fn has_fix(&self) -> bool {
        true
    }
    fn fix(
        &self,
        _ctx: &Context<'_>,
        finding: &Finding,
        backup: &mut DoctorBackup,
    ) -> Result<String, String> {
        let Detail::Paths(dirs) = &finding.detail else {
            return Err("nothing to move".to_owned());
        };
        for dir in dirs {
            io(backup.move_in("engine-runs", dir, None))?;
        }
        Ok(format!("Moved {} into the backup.", dirs.len()))
    }
}

// ---- messages-db ---------------------------------------------------------------------------------

const DB: &str = "messages.db";
/// `START_CHECK_MAX_BYTES`: above this, the check and the copy before a checkpoint are not done at start.
pub const START_CHECK_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// `LARGE_WAL_BYTES`: a log this big is folded back into the database.
pub const LARGE_WAL_BYTES: u64 = 64 * 1024 * 1024;

fn size(path: &str) -> u64 {
    std::fs::metadata(path).map_or(0, |metadata| metadata.len())
}

/// `Math.round(bytes / 1024 / 1024)`.
fn megabytes(bytes: u64) -> u64 {
    (bytes as f64 / 1024.0 / 1024.0 + 0.5).floor() as u64
}

/// SQLite's message as `node:sqlite` gives it: the engine's own words, without the path this binding adds.
fn sqlite_text(error: &rusqlite::Error) -> (Option<i32>, String) {
    match error {
        rusqlite::Error::SqliteFailure(code, message) => {
            let text = message.clone().unwrap_or_else(|| code.to_string());
            let text = match text.split_once(": /") {
                Some((words, _)) if words == "unable to open database file" => words.to_owned(),
                _ => text,
            };
            (Some(code.extended_code), text)
        }
        other => (None, other.to_string()),
    }
}

/// `quickCheck`: SQLite's integrity check without the slow comparison of every index with its table.
fn quick_check(file: &str, busy_timeout_ms: u64) -> Verdict {
    let look = || -> rusqlite::Result<Vec<String>> {
        let db = Connection::open_with_flags(
            file,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(std::time::Duration::from_millis(busy_timeout_ms))?;
        let mut statement = db.prepare("PRAGMA quick_check(20)")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect()
    };
    match look() {
        Ok(lines) if lines.len() == 1 && lines[0] == "ok" => Verdict::Sound,
        Ok(lines) => Verdict::Damaged(format!(
            "{} problem{} (first: {})",
            lines.len(),
            plural(lines.len()),
            lines
                .first()
                .map_or_else(|| "unknown".to_owned(), |line| slice_units(line, 160))
        )),
        Err(error) => {
            let (code, text) = sqlite_text(&error);
            let text = slice_units(&text, 160);
            // The result codes that mean the file itself is damaged: SQLITE_CORRUPT and SQLITE_NOTADB.
            if code.is_some_and(|code| matches!(code & 0xff, 11 | 26)) {
                Verdict::Damaged(text)
            } else {
                Verdict::Unchecked(text)
            }
        }
    }
}

#[cfg(unix)]
fn free_bytes(dir: &str) -> Option<u64> {
    let stats = rustix::fs::statvfs(dir).ok()?;
    Some(stats.f_bavail.saturating_mul(stats.f_frsize))
}

#[cfg(not(unix))]
fn free_bytes(_dir: &str) -> Option<u64> {
    None
}

/// `messages.db`: SQLite's own check says whether the file is sound; a damaged one is for a person. A
/// write-ahead log grown large is folded in, after both files are copied into the backup.
pub struct MessagesDbCheck {
    pub start_check_max_bytes: u64,
    pub large_wal_bytes: u64,
    pub busy_timeout_ms: u64,
}

impl Default for MessagesDbCheck {
    fn default() -> Self {
        Self {
            start_check_max_bytes: START_CHECK_MAX_BYTES,
            large_wal_bytes: LARGE_WAL_BYTES,
            busy_timeout_ms: 5_000,
        }
    }
}

impl Check for MessagesDbCheck {
    fn id(&self) -> &'static str {
        "messages-db"
    }
    fn title(&self) -> &'static str {
        "Messages database"
    }
    fn looks_at(&self) -> String {
        format!("{DB}, {DB}-wal")
    }
    fn check(&self, ctx: &Context<'_>) -> Result<Finding, String> {
        let file = join(&[ctx.data_dir, DB]);
        if !exists(&file) {
            return Ok(Finding::ok("Not there yet."));
        }
        let (db_bytes, wal_bytes) = (size(&file), size(&format!("{file}-wal")));
        // The check reads the log as well as the database.
        let readable =
            ctx.mode != Mode::Start || db_bytes + wal_bytes <= self.start_check_max_bytes;
        // SQLite's check runs in the first look only: a look again before or after a fix goes by the sizes.
        let verdict = match ctx.earlier {
            Some(earlier) => match &earlier.detail {
                Detail::Db { verdict, .. } => verdict.clone(),
                _ => None,
            },
            None if readable => Some(quick_check(&file, self.busy_timeout_ms)),
            None => None,
        };
        let detail = |file: Option<String>| Detail::Db {
            file,
            verdict: verdict.clone(),
        };
        match &verdict {
            Some(Verdict::Damaged(text)) => {
                return Ok(Finding::problem(format!("SQLite finds the database damaged: {text}."))
                    .detail(detail(None))
                    .instruction("Stop the server and put back messages.db from the copy taken before the last update (./update.sh --rollback) or from a workspace backup. The doctor does not rewrite it."));
            }
            Some(Verdict::Unchecked(reason)) => {
                return Ok(Finding::problem(format!("Could not check messages.db: {reason}."))
                    .detail(detail(None))
                    .instruction("Make sure the server's user can read messages.db and no other program holds it, then run openmausbot doctor --data again."));
            }
            Some(Verdict::Sound) | None => {}
        }
        let checked = if verdict.is_some() {
            "SQLite finds it sound".to_owned()
        } else {
            format!(
                "{} MB with its log: checked only by openmausbot doctor --data",
                megabytes(db_bytes + wal_bytes)
            )
        };
        if wal_bytes > self.large_wal_bytes {
            let room =
                free_bytes(ctx.data_dir).is_none_or(|free| free > 2 * (db_bytes + wal_bytes));
            let mut finding = Finding::problem(format!(
                "{checked}; its write-ahead log is {} MB.",
                megabytes(wal_bytes)
            ))
            .fixable(room && readable)
            .detail(detail(Some(file)));
            if !room {
                finding.instruction = Some("There is not room to copy it first: free some disk, then run openmausbot doctor --data --fix.".to_owned());
            } else if !readable {
                finding.instruction = Some("Too large to copy as the server starts: stop the server, then run openmausbot doctor --data --fix.".to_owned());
            }
            return Ok(finding);
        }
        Ok(Finding::ok(format!("{checked}.")).detail(detail(None)))
    }
    fn has_fix(&self) -> bool {
        true
    }
    fn fix(
        &self,
        _ctx: &Context<'_>,
        finding: &Finding,
        backup: &mut DoctorBackup,
    ) -> Result<String, String> {
        let Detail::Db {
            file: Some(file), ..
        } = &finding.detail
        else {
            return Err("no database to fold".to_owned());
        };
        io(backup.copy("messages-db", file, None))?;
        for extra in [format!("{file}-wal"), format!("{file}-shm")] {
            if exists(&extra) {
                io(backup.copy("messages-db", &extra, None))?;
            }
        }
        let fold = || -> rusqlite::Result<i64> {
            let db = Connection::open(file)?;
            db.busy_timeout(std::time::Duration::from_millis(self.busy_timeout_ms))?;
            db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                row.get::<_, i64>(0)
            })
        };
        match fold() {
            Ok(0) => Ok("Folded the write-ahead log back into the database.".to_owned()),
            Ok(_) => Err("another connection holds the database".to_owned()),
            Err(error) => Err(sqlite_text(&error).1),
        }
    }
}

// ---- secret-modes --------------------------------------------------------------------------------

/// `SECRET_FILES`: files holding keys, sign-ins or conversations are the server user's alone (0600).
pub const SECRET_FILES: [&str; 8] = [
    "config.json",
    "sessions.json",
    "bots.json",
    "groups.json",
    "messages.db",
    "webhooks.json",
    "tunnel-account.json",
    "browser-engine-key",
];

/// A file others can read is made owner-only again; its old mode is written down in the backup, and its
/// contents are not copied there: a second copy of a secret is what this check is against.
pub struct SecretModesCheck;

impl Check for SecretModesCheck {
    fn id(&self) -> &'static str {
        "secret-modes"
    }
    fn title(&self) -> &'static str {
        "Private files"
    }
    fn looks_at(&self) -> String {
        SECRET_FILES.join(", ")
    }
    #[cfg(unix)]
    fn check(&self, ctx: &Context<'_>) -> Result<Finding, String> {
        use std::os::unix::fs::PermissionsExt;
        let mut loose = Vec::new();
        for name in SECRET_FILES {
            let path = join(&[ctx.data_dir, name]);
            if let Ok(metadata) = std::fs::symlink_metadata(&path) {
                let mode = metadata.permissions().mode();
                if metadata.is_file() && mode & 0o077 != 0 {
                    loose.push(Loose {
                        name: name.to_owned(),
                        path,
                        mode: mode & 0o777,
                    });
                }
            }
        }
        if loose.is_empty() {
            return Ok(Finding::ok("Only the server's user can read them."));
        }
        let listed: Vec<String> = loose
            .iter()
            .map(|file| format!("{} (0{:o})", file.name, file.mode))
            .collect();
        Ok(
            Finding::problem(format!("Others can read {}.", listed.join(", ")))
                .fixable(true)
                .detail(Detail::Loose(loose)),
        )
    }
    #[cfg(not(unix))]
    fn check(&self, _ctx: &Context<'_>) -> Result<Finding, String> {
        Ok(Finding::ok("Not checked on Windows."))
    }
    fn has_fix(&self) -> bool {
        true
    }
    fn fix(
        &self,
        _ctx: &Context<'_>,
        finding: &Finding,
        backup: &mut DoctorBackup,
    ) -> Result<String, String> {
        let Detail::Loose(loose) = &finding.detail else {
            return Err("nothing loose".to_owned());
        };
        for file in loose {
            io(backup.note(
                "secret-modes",
                "made owner-only (0600); the old mode is here",
                &file.path,
                Some(file.mode),
            ))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                io(std::fs::set_permissions(
                    &file.path,
                    std::fs::Permissions::from_mode(0o600),
                ))?;
            }
        }
        let names: Vec<&str> = loose.iter().map(|file| file.name.as_str()).collect();
        Ok(format!("Made {} owner-only.", names.join(", ")))
    }
}

// ---- settings-file -------------------------------------------------------------------------------

/// `^config\.json\.bak\.\d{8}-\d{6}(?:-\d+)?$`: a dated copy the settings' own command keeps.
fn is_dated_copy(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("config.json.bak.") else {
        return false;
    };
    let bytes = rest.as_bytes();
    let digits = |part: &[u8]| !part.is_empty() && part.iter().all(u8::is_ascii_digit);
    if bytes.len() < 15 || !digits(&bytes[..8]) || bytes[8] != b'-' || !digits(&bytes[9..15]) {
        return false;
    }
    match &bytes[15..] {
        [] => true,
        [b'-', more @ ..] => digits(more),
        _ => false,
    }
}

/// `config.json`: a server that cannot read it starts on defaults, without its keys and connections.
/// The doctor only says so.
pub struct SettingsFileCheck;

impl Check for SettingsFileCheck {
    fn id(&self) -> &'static str {
        "settings-file"
    }
    fn title(&self) -> &'static str {
        "Settings file"
    }
    fn looks_at(&self) -> String {
        "config.json".to_owned()
    }
    fn check(&self, ctx: &Context<'_>) -> Result<Finding, String> {
        let file = join(&[ctx.data_dir, "config.json"]);
        let text = match read_text(&file) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Finding::ok("Not there yet."));
            }
            Err(_) => {
                return Ok(Finding::problem("config.json cannot be read by this user.")
                    .instruction(format!(
                        "Give the server's user the file back (chown <user> {file})."
                    )));
            }
        };
        if let Ok(Value::Object(_)) =
            serde_json::from_str::<Value>(text.strip_prefix('\u{feff}').unwrap_or(&text))
        {
            return Ok(Finding::ok("Reads."));
        }
        let copies = std::fs::read_dir(ctx.data_dir).map_or(0, |entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| is_dated_copy(name))
                .count()
        });
        let instruction = if copies > 0 {
            format!(
                "Stop the server, then: openmausbot config backups, and openmausbot config restore latest ({copies} dated cop{} kept). The file it replaces is kept too.",
                if copies == 1 { "y" } else { "ies" }
            )
        } else {
            "Stop the server and put back config.json from a backup, or the data folder from the copy taken before the last update (./update.sh --rollback).".to_owned()
        };
        Ok(Finding::problem("config.json cannot be understood, so the server runs on default settings, without its keys.").instruction(instruction))
    }
}

/// `defaultChecks()`, in this order: the registry looks at temp files before they are moved aside, since
/// one may be its only whole copy.
pub fn default_checks() -> Vec<Box<dyn Check>> {
    vec![
        Box::new(DataFormatCheck),
        Box::new(LeaseCheck),
        Box::new(FoldersCheck),
        Box::new(RegistryCheck),
        Box::new(TempFilesCheck),
        Box::new(EngineRunsCheck),
        Box::new(MessagesDbCheck::default()),
        Box::new(SecretModesCheck),
        Box::new(SettingsFileCheck),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dated_copies_and_run_tags_are_told_by_the_originals_patterns() {
        for name in [
            "config.json.bak.20261124-220145",
            "config.json.bak.20261124-220145-2",
            "config.json.bak.20261124-220145-17",
        ] {
            assert!(is_dated_copy(name), "{name}");
        }
        for name in [
            "config.json.bak",
            "config.json.bak.2026-11-24",
            "config.json.bak.20261124-220145-",
            "config.json.bak.20261124-220145x",
            "config.json.bak.20261124-22014",
        ] {
            assert!(!is_dated_copy(name), "{name}");
        }
        assert!(is_run_tag("0123456789abcdef0123456789abcdef"));
        assert!(!is_run_tag("0123456789ABCDEF0123456789ABCDEF"));
        assert!(!is_run_tag("short"));
        assert_eq!(
            (
                megabytes(0),
                megabytes(524_288),
                megabytes(524_287),
                megabytes(67_108_864 + 1)
            ),
            (0, 1, 0, 64)
        );
    }
}
