//! What `scripts/doctor-diff.sh` cannot set up from outside: limits only code can lower (a large
//! write-ahead log, a database too large to read at start, the backups kept), and temp files carrying
//! this very process's pid. Everything else about the doctor is compared with the original there.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use doctor_rs::backup::{BackupLimits, DoctorBackup};
use doctor_rs::checks::MessagesDbCheck;
use doctor_rs::types::{Check, ResultStatus};
use doctor_rs::{Mode, RunOptions, doctor_at_start, run_doctor};

struct Place(PathBuf);

impl Place {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "orb-doctor-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(dir.join("events")).expect("events");
        std::fs::create_dir_all(dir.join("native")).expect("native");
        Self(dir)
    }

    fn dir(&self) -> &str {
        self.0.to_str().expect("a UTF-8 path")
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn now() -> f64 {
    1_795_575_734_790.0
}

/// A database in write-ahead mode whose log holds `rows` rows not folded back yet; the connection is
/// returned so the log stays (closing the last connection folds it).
fn database_with_a_log(place: &Place, rows: usize) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(place.file("messages.db")).expect("a database");
    db.pragma_update(None, "journal_mode", "WAL").expect("WAL");
    db.pragma_update(None, "wal_autocheckpoint", 0)
        .expect("no automatic checkpoint");
    db.execute_batch("CREATE TABLE t (body TEXT)")
        .expect("a table");
    for n in 0..rows {
        db.execute(
            "INSERT INTO t VALUES (?)",
            [format!("{n} {}", "x".repeat(900))],
        )
        .expect("a row");
    }
    db
}

#[test]
fn a_large_write_ahead_log_is_folded_back_after_both_files_are_copied() {
    let place = Place::new();
    let writer = database_with_a_log(&place, 200);
    let wal = place.file("messages.db-wal");
    let before = std::fs::metadata(&wal).expect("a log").len();
    assert!(before > 100_000, "{before}");
    // The writer goes away without folding its log, as a server that was killed.
    std::mem::forget(writer);

    let small_log = |limit: u64| -> Vec<Box<dyn Check>> {
        vec![Box::new(MessagesDbCheck {
            large_wal_bytes: limit,
            ..MessagesDbCheck::default()
        })]
    };
    let mut look = RunOptions::new(place.dir(), "0.1.177", Mode::Command, false);
    look.checks = Some(small_log(64 * 1024));
    look.now = Some(&now);
    let report = run_doctor(look);
    assert_eq!(report.checks[0].status, ResultStatus::Problem);
    // `Math.round(bytes / 1024 / 1024)` of the log's size.
    let megabytes = (before as f64 / 1024.0 / 1024.0 + 0.5).floor();
    assert_eq!(
        report.checks[0].summary,
        format!("SQLite finds it sound; its write-ahead log is {megabytes} MB.")
    );
    assert!(report.checks[0].fixable);
    assert_eq!(report.backup, None);

    let mut fix = RunOptions::new(place.dir(), "0.1.177", Mode::Start, true);
    fix.checks = Some(small_log(64 * 1024));
    fix.now = Some(&now);
    let report = run_doctor(fix);
    assert_eq!(
        report.checks[0].status,
        ResultStatus::Fixed,
        "{:?}",
        report.checks[0]
    );
    assert_eq!(
        report.checks[0].fixed.as_deref(),
        Some("Folded the write-ahead log back into the database.")
    );
    assert_eq!(report.checks[0].repaired, Some(true));
    assert_eq!(std::fs::metadata(&wal).map_or(0, |log| log.len()), 0);
    // Both files were copied first, at the same paths under the run's folder.
    let backup = PathBuf::from(report.backup.expect("a backup"));
    assert_eq!(
        backup.file_name().and_then(|name| name.to_str()),
        Some("2026-11-25T03-02-14Z")
    );
    assert_eq!(
        std::fs::metadata(backup.join("messages.db-wal"))
            .expect("the log's copy")
            .len(),
        before
    );
    assert!(backup.join("messages.db").exists());
    let manifest = std::fs::read_to_string(backup.join("manifest.json")).expect("a manifest");
    assert!(
        manifest.contains("\"check\": \"messages-db\"")
            && manifest.contains("\"action\": \"copied before the fix\"")
    );
    // The rows are all there after the fold.
    let db = rusqlite::Connection::open(place.file("messages.db")).expect("the database");
    assert_eq!(
        db.query_row("SELECT count(*) FROM t", [], |row| row.get::<_, i64>(0))
            .expect("a count"),
        200
    );
}

#[test]
fn a_database_too_large_to_read_as_the_server_starts_is_left_to_the_command() {
    let place = Place::new();
    let writer = database_with_a_log(&place, 50);
    std::mem::forget(writer);
    let tiny = || -> Vec<Box<dyn Check>> {
        vec![Box::new(MessagesDbCheck {
            start_check_max_bytes: 1_000,
            large_wal_bytes: 1_000,
            ..MessagesDbCheck::default()
        })]
    };
    let mut start = RunOptions::new(place.dir(), "0.1.177", Mode::Start, true);
    start.checks = Some(tiny());
    start.now = Some(&now);
    let report = run_doctor(start);
    assert_eq!(report.checks[0].status, ResultStatus::Problem);
    assert!(report.checks[0].summary.starts_with("0 MB with its log: checked only by openmausbot doctor --data; its write-ahead log is 0 MB."), "{}", report.checks[0].summary);
    assert_eq!(
        report.checks[0].instruction.as_deref(),
        Some(
            "Too large to copy as the server starts: stop the server, then run openmausbot doctor --data --fix."
        )
    );
    assert!(!report.checks[0].fixable);
    assert_eq!(report.backup, None);
    // The command reads it at any size.
    let mut command = RunOptions::new(place.dir(), "0.1.177", Mode::Command, false);
    command.checks = Some(tiny());
    command.now = Some(&now);
    assert!(
        run_doctor(command).checks[0]
            .summary
            .starts_with("SQLite finds it sound;")
    );
}

#[test]
fn a_temp_file_with_this_processs_pid_is_a_predecessors_only_when_older_than_this_process() {
    let place = Place::new();
    let pid = std::process::id();
    let name = format!("bots.json.{pid}.3978709f-9e07-42d7-b448-2a9a8d4376a7.tmp");
    std::fs::write(place.file(&name), "[]").expect("a temp file");
    // Written by this process, after it started: a save in flight, never touched.
    let mut ours = RunOptions::new(place.dir(), "0.1.177", Mode::Start, true);
    ours.now = Some(&now);
    ours.started_at = Some(0.0);
    let report = run_doctor(ours);
    let temp_files = report
        .checks
        .iter()
        .find(|result| result.id == "temp-files")
        .expect("the check");
    assert_eq!(
        (temp_files.status, temp_files.summary.as_str()),
        (ResultStatus::Ok, "None.")
    );
    assert!(place.file(&name).exists());
    // The same pid, in a file from before this process started: a restarted container's predecessor.
    let mut predecessor = RunOptions::new(place.dir(), "0.1.177", Mode::Start, true);
    predecessor.now = Some(&now);
    predecessor.started_at = Some(f64::MAX);
    let report = run_doctor(predecessor);
    let temp_files = report
        .checks
        .iter()
        .find(|result| result.id == "temp-files")
        .expect("the check");
    assert_eq!(temp_files.status, ResultStatus::Fixed);
    assert_eq!(
        temp_files.summary,
        "1 temp file left by save that did not finish (bots.json)."
    );
    assert!(!place.file(&name).exists());
    assert!(
        PathBuf::from(report.backup.expect("a backup"))
            .join(&name)
            .exists()
    );
}

#[test]
fn older_backups_go_beyond_the_newest_runs_unless_they_hold_a_registry_copy() {
    let place = Place::new();
    let root = place.file("doctor-backups");
    let run = |name: &str, check: &str| {
        std::fs::create_dir_all(root.join(name)).expect("a run");
        std::fs::write(
            root.join(name).join("manifest.json"),
            format!("{{\"entries\":[{{\"check\":\"{check}\"}}]}}"),
        )
        .expect("a manifest");
    };
    run("2026-11-20T00-00-00Z", "temp-files");
    run("2026-11-21T00-00-00Z", "registry");
    run("2026-11-22T00-00-00Z", "secret-modes");
    run("2026-11-23T00-00-00Z", "folders");
    run("2025-01-01T00-00-00Z", "registry");
    std::fs::create_dir_all(root.join("not-a-run")).expect("a folder");
    let limits = BackupLimits {
        kept: 2,
        ..BackupLimits::default()
    };
    let mut backup = DoctorBackup::new(place.dir(), &now, limits);
    backup
        .note(
            "folders",
            "folder made",
            &format!("{}/events", place.dir()),
            None,
        )
        .expect("a note");
    let mut left: Vec<String> = std::fs::read_dir(&root)
        .expect("backups")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .into_string()
                .expect("a name")
        })
        .collect();
    left.sort();
    // This run and the one before it stay; of the older ones, only the registry copy from the last 30 days.
    assert_eq!(
        left,
        [
            "2026-11-21T00-00-00Z",
            "2026-11-23T00-00-00Z",
            "2026-11-25T03-02-14Z",
            "not-a-run"
        ]
    );
    // A second run in the same second gets its own folder.
    let mut again = DoctorBackup::new(place.dir(), &now, BackupLimits::default());
    again
        .note(
            "folders",
            "folder made",
            &format!("{}/native", place.dir()),
            Some(0o644),
        )
        .expect("a note");
    assert!(
        again
            .path()
            .expect("a folder")
            .ends_with("2026-11-25T03-02-14Z-2")
    );
    let manifest =
        std::fs::read_to_string(format!("{}/manifest.json", again.path().expect("a folder")))
            .expect("a manifest");
    assert!(manifest.contains("\"mode\": \"0644\""), "{manifest}");
}

#[test]
fn the_doctor_runs_once_for_a_version_and_again_for_the_next() {
    let place = Place::new();
    std::fs::write(place.file("config.json"), "{}").expect("config.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            place.file("config.json"),
            std::fs::Permissions::from_mode(0o644),
        )
        .expect("a loose mode");
    }
    let start = |version: &'static str| {
        let mut log = Vec::new();
        let mut options = RunOptions::new(place.dir(), version, Mode::Start, true);
        options.now = Some(&now);
        let summary =
            doctor_at_start(options, &mut |line| log.push(line.to_owned())).expect("a summary");
        (summary.to_json(), log)
    };
    let (first, log) = start("0.1.177");
    assert_eq!(first["thisStart"], true);
    assert_eq!(first["checked"], 9);
    #[cfg(unix)]
    {
        assert_eq!(first["fixed"], serde_json::json!(["secret-modes"]));
        assert_eq!(
            log[0],
            "[doctor] secret-modes: Others can read config.json (0644). Fixed: Made config.json owner-only."
        );
        assert!(log[1].starts_with("[doctor] first start of 0.1.177: 9 checks, 1 fixed, 0 need a person; what was changed was copied to "), "{}", log[1]);
    }
    let (second, log) = start("0.1.177");
    assert_eq!(second["thisStart"], false);
    assert_eq!(second["fixed"], first["fixed"]);
    assert!(log.is_empty());
    let (next, log) = start("0.1.178");
    assert_eq!(next["thisStart"], true);
    assert_eq!(
        log.last().map(String::as_str),
        Some(
            "[doctor] first start of 0.1.178 (last: 0.1.177): 9 checks, 0 fixed, 0 need a person."
        )
    );
}
