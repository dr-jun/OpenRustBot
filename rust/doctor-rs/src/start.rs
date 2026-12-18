//! The doctor as a server starts (`server/doctor/start.ts`): on the first start of a version (the
//! version that last started is kept in `doctor-state.json`), after the folder's lease is this server's
//! and before anything loads the registries or the messages. It applies the safe fixes, logs a line for
//! each finding, and keeps a short summary for `/api/health`. It never stops the server.

use std::io::Write;

use data_dir_lease_rs::path::join;
use serde_json::{Value, json};

use crate::run::{RunOptions, report_lines, run_doctor};
use crate::types::{DoctorReport, Mode, ResultStatus};

pub const DOCTOR_STATE_FILE: &str = "doctor-state.json";

/// `DoctorSummary`: for the health report. Counts and check names, never a path or a file's contents.
#[derive(Debug, Clone, PartialEq)]
pub struct DoctorSummary {
    /// When the doctor last ran on this folder, and for which version.
    pub at: Value,
    pub version: Value,
    pub checked: Value,
    pub fixed: Value,
    pub problems: Value,
    /// Whether it ran as this server started (false: it ran at an earlier start of this version).
    pub this_start: bool,
}

impl DoctorSummary {
    /// `{ ...summary, thisStart }`.
    pub fn to_json(&self) -> Value {
        json!({
            "at": self.at,
            "version": self.version,
            "checked": self.checked,
            "fixed": self.fixed,
            "problems": self.problems,
            "thisStart": self.this_start,
        })
    }
}

/// `summaryOf`.
pub fn summary_of(report: &DoctorReport) -> Value {
    json!({
        "at": report.at,
        "version": report.version,
        "checked": report.counts.checked,
        "fixed": report.checks.iter().filter(|result| result.repaired == Some(true)).map(|result| result.id).collect::<Vec<_>>(),
        "problems": report.checks.iter().filter(|result| matches!(result.status, ResultStatus::Problem | ResultStatus::Failed)).map(|result| result.id).collect::<Vec<_>>(),
    })
}

/// `readState`: `{ version, summary }`, or nothing usable.
fn read_state(data_dir: &str) -> Option<(String, Value)> {
    let text = std::fs::read(join(&[data_dir, DOCTOR_STATE_FILE])).ok()?;
    let state: Value = serde_json::from_str(&String::from_utf8_lossy(&text)).ok()?;
    let version = state.get("version")?.as_str()?.to_owned();
    // `state.summary && typeof state.summary === "object"`: an array is one too.
    let summary = state
        .get("summary")
        .filter(|summary| summary.is_object() || summary.is_array())?;
    Some((version, summary.clone()))
}

fn summary_from(summary: &Value, this_start: bool) -> DoctorSummary {
    let field = |key: &str| summary.get(key).cloned().unwrap_or(Value::Null);
    DoctorSummary {
        at: field("at"),
        version: field("version"),
        checked: field("checked"),
        fixed: field("fixed"),
        problems: field("problems"),
        this_start,
    }
}

/// `writeFileAtomic(path, text, { mode })`: a temp file beside it, synced, renamed over it. Without a
/// mode the file is made as any file is (0666 less the umask).
pub fn write_atomic(path: &str, text: &str, mode: Option<u32>) -> std::io::Result<()> {
    let tmp = format!("{path}.{}.{}.tmp", std::process::id(), uuid::Uuid::new_v4());
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut file = options.open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// `doctorAtStart`: `log` gets each line the original prints. `None` only when the doctor could not run.
pub fn doctor_at_start(
    mut options: RunOptions<'_>,
    log: &mut dyn FnMut(&str),
) -> Option<DoctorSummary> {
    let (data_dir, version) = (options.data_dir, options.version);
    let state = read_state(data_dir);
    if let Some((last, summary)) = &state
        && last == version
    {
        return Some(summary_from(summary, false));
    }
    options.mode = Mode::Start;
    options.fix = true;
    let report = run_doctor(options);
    for line in report_lines(&report) {
        log(&format!("[doctor] {line}"));
    }
    let first = match &state {
        Some((last, _)) => format!("first start of {version} (last: {last})"),
        None => format!("first start of {version}"),
    };
    log(&format!(
        "[doctor] {first}: {} checks, {} fixed, {} need a person{}.",
        report.counts.checked,
        report.counts.fixed,
        report.counts.problems,
        report
            .backup
            .as_ref()
            .map_or_else(String::new, |backup| format!(
                "; what was changed was copied to {backup} first"
            )),
    ));
    let summary = summary_of(&report);
    let text = serde_json::to_string_pretty(&json!({ "version": version, "summary": summary }))
        .unwrap_or_default();
    if let Err(error) = write_atomic(
        &join(&[data_dir, DOCTOR_STATE_FILE]),
        &format!("{text}\n"),
        Some(0o600),
    ) {
        log(&format!(
            "[doctor] could not record this version in {DOCTOR_STATE_FILE} ({error}); it runs again at the next start."
        ));
    }
    Some(summary_from(&summary, true))
}
