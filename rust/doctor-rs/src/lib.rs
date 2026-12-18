//! The data-folder doctor of OpenMausBot v0.1.177 (`f02fb41`, `server/doctor`) in Rust.
//!
//! Nine checks look at a server's data folder; the repairs that cannot lose data run only in a process
//! that holds the folder's lease, each after the backup has a copy of what it changes. It runs at the
//! first start of a version and as `doctor --data [--fix]`.
//!
//! - [`checks`]: data format, lease, folders, registries, unfinished saves, engine-run records, the
//!   messages database, private files' modes, the settings file.
//! - [`run`]: the runner and the report. [`start`]: the run as a server starts, and its summary for
//!   `/api/health`. [`command`]: what `doctor --data` prints.
//! - [`backup`]: `doctor-backups/<time>/` and its manifest. [`files`]: what the checks share.
//!
//! `scripts/doctor-diff.sh` runs the original's doctor and this one on copies of the same data folders
//! and compares the reports and what is left on disk.
//!
//! Feature: `F39` (doctor), with `F02` (data directory) and `F30` (rollback: a newer format is refused).
//!
//! Where the two differ by construction: when a check or a fix itself fails, the words after "The check
//! itself failed:" and "The fix failed:" are this platform's error text, not Node's.

pub mod backup;
pub mod checks;
pub mod command;
pub mod files;
pub mod run;
pub mod start;
pub mod types;

pub use checks::{SERVER_FOLDERS, check_data_format, stamp_data_format};
pub use run::{RunOptions, report_lines, run_doctor};
pub use start::{DoctorSummary, doctor_at_start};
pub use types::{DoctorReport, Mode};

use std::sync::OnceLock;

static STARTED: OnceLock<f64> = OnceLock::new();

/// `performance.timeOrigin`: when this process started, in ms since the epoch. A program calls this
/// first thing, so the moment is its start; the first call fixes it.
pub fn process_started() -> f64 {
    *STARTED.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |since| since.as_nanos() as f64 / 1e6)
    })
}
