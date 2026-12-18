//! Runs the checks, and with `fix` the repairs that cannot lose data (`server/doctor/run.ts`). Every
//! check is looked at first; repairs run only when nothing blocks (a data format this version cannot
//! read), and only in a process that holds the data folder's lease: the server as it starts, or
//! `doctor --data --fix`, which takes the lease for its run and changes nothing while a server uses the
//! folder, and only as the folder's owner. Each repair looks again right before it runs, and once more
//! after; those looks skip what is slow to read and take it from the first look.

use data_dir_lease_rs::{AcquireOptions, Description, LeaseState, Leases};

use crate::backup::{BackupLimits, DoctorBackup};
use crate::checks::default_checks;
use crate::files::{iso, pid_alive, slice_units};
use crate::types::{
    Check, CheckResult, Context, Counts, Detail, DoctorReport, Finding, FixRun, Mode, ResultStatus,
    Status,
};

/// `RunDoctorOptions`.
pub struct RunOptions<'a> {
    pub data_dir: &'a str,
    pub version: &'a str,
    pub mode: Mode,
    pub fix: bool,
    /// The checks to run; the nine default ones when `None`.
    pub checks: Option<Vec<Box<dyn Check>>>,
    pub now: Option<&'a dyn Fn() -> f64>,
    pub pid_alive: Option<&'a dyn Fn(u32) -> bool>,
    /// When this process started (ms since the epoch); [`crate::process_started`] when `None`.
    pub started_at: Option<f64>,
    /// The lease protocol: who holds the folder, and, in "command" mode, taking it for the repairs.
    pub leases: Option<Leases>,
    /// This server's own engine-run tag.
    pub own_engine_run: Option<&'a str>,
    pub backup_limits: BackupLimits,
}

impl<'a> RunOptions<'a> {
    pub fn new(data_dir: &'a str, version: &'a str, mode: Mode, fix: bool) -> Self {
        Self {
            data_dir,
            version,
            mode,
            fix,
            checks: None,
            now: None,
            pid_alive: None,
            started_at: None,
            leases: None,
            own_engine_run: None,
            backup_limits: BackupLimits::default(),
        }
    }
}

/// `errorText`: the first 300 characters of what went wrong.
fn error_text(error: &str) -> String {
    slice_units(error, 300)
}

fn look(check: &dyn Check, ctx: &Context<'_>) -> Finding {
    match check.check(ctx) {
        Ok(finding) => finding,
        Err(error) => {
            let mut finding =
                Finding::problem(format!("The check itself failed: {}", error_text(&error)));
            finding.failed = true;
            finding
        }
    }
}

fn result_of(check: &dyn Check, finding: &Finding) -> CheckResult {
    CheckResult {
        id: check.id(),
        title: check.title(),
        looks_at: check.looks_at(),
        status: if finding.failed {
            ResultStatus::Failed
        } else if finding.status == Status::Ok {
            ResultStatus::Ok
        } else {
            ResultStatus::Problem
        },
        summary: finding.summary.clone(),
        // The lease is repaired by taking it, which the runner does itself before any fix.
        fixable: finding.fixable && (check.has_fix() || check.id() == "lease"),
        blocking: finding.blocking,
        instruction: finding.instruction.clone(),
        fixed: None,
        repaired: None,
    }
}

fn wants_fix(check: &dyn Check, finding: &Finding) -> bool {
    check.has_fix() && finding.status == Status::Problem && (finding.fixable || finding.keep_copy)
}

/// The user ids of this process and of the data folder's owner, when they differ (POSIX only).
#[cfg(unix)]
fn other_owner(data_dir: &str) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    let euid = rustix::process::geteuid().as_raw();
    let owner = std::fs::metadata(data_dir).ok()?.uid();
    (owner != euid).then_some((euid, owner))
}

#[cfg(not(unix))]
fn other_owner(_data_dir: &str) -> Option<(u32, u32)> {
    None
}

fn system_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |since| since.as_millis() as f64)
}

#[cfg(unix)]
fn system_leases() -> Option<Leases> {
    Some(Leases::system())
}

#[cfg(not(unix))]
fn system_leases() -> Option<Leases> {
    None
}

/// `runDoctor`.
pub fn run_doctor(options: RunOptions<'_>) -> DoctorReport {
    let now: &dyn Fn() -> f64 = options.now.unwrap_or(&system_now);
    let alive: &dyn Fn(u32) -> bool = options.pid_alive.unwrap_or(&pid_alive);
    let leases = options.leases.or_else(system_leases);
    let data_dir = options.data_dir;
    let describe = |dir: &str| -> Description {
        match leases.as_ref().map(|leases| leases.describe(dir)) {
            Some(Ok(description)) => description,
            // A directory the lease cannot even name, or a platform it does not ask: taken as unreadable.
            Some(Err(_)) | None => Description {
                state: LeaseState::Invalid,
                path: data_dir_lease_rs::path::join(&[dir, "openmausbot-server.lease"]),
                holder: None,
            },
        }
    };
    let ctx = Context {
        data_dir,
        version: options.version,
        mode: options.mode,
        now,
        started_at: options.started_at.unwrap_or_else(crate::process_started),
        pid: std::process::id(),
        pid_alive: alive,
        describe_lease: &describe,
        own_engine_run: options.own_engine_run,
        earlier: None,
    };
    let checks = options.checks.unwrap_or_else(default_checks);
    let findings: Vec<Finding> = checks
        .iter()
        .map(|check| look(check.as_ref(), &ctx))
        .collect();
    let mut results: Vec<CheckResult> = checks
        .iter()
        .zip(&findings)
        .map(|(check, finding)| result_of(check.as_ref(), finding))
        .collect();
    let mut backup = DoctorBackup::new(data_dir, now, options.backup_limits);
    let mut fix = FixRun {
        asked: options.fix,
        ran: false,
        why: None,
    };

    if options.fix {
        let mut held = None;
        let blocked = results.iter().find(|result| result.blocking);
        let lease_at = checks.iter().position(|check| check.id() == "lease");
        let holder = lease_at.and_then(|at| match &findings[at].detail {
            Detail::Lease(holder) => Some(holder.clone()),
            _ => None,
        });
        let folders_at = checks.iter().position(|check| check.id() == "folders");
        let no_folder = folders_at
            .is_some_and(|at| findings[at].status == Status::Problem && !findings[at].fixable);
        if let Some(blocked) = blocked {
            fix.why = Some(format!(
                "{}: {} Nothing was changed.",
                blocked.title, blocked.summary
            ));
        } else if let (true, Some(at)) = (no_folder, folders_at) {
            fix.why = Some(format!("{} Nothing was changed.", results[at].summary));
        } else if options.mode == Mode::Command {
            let state = holder.as_ref().map(|holder| holder.state.clone());
            let holder_pid = holder
                .as_ref()
                .and_then(|holder| holder.holder.as_ref())
                .map_or(0, |held| held.pid);
            // What a fix moves keeps its owner, and what it copies or makes would be this user's: a server
            // running as the folder's owner could then not read or tidy it.
            if let Some((euid, owner)) = other_owner(data_dir) {
                fix.why = Some(format!(
                    "The data folder belongs to user {owner}, and this runs as user {euid}. Run it as the folder's owner. Nothing was changed."
                ));
            } else if state == Some(LeaseState::Alive) {
                fix.why = Some(format!(
                    "A server is using the data folder (process {holder_pid}). Stop it, then run this again. Nothing was changed."
                ));
            } else if let (Some(LeaseState::OtherMachine | LeaseState::Invalid), Some(at)) =
                (&state, lease_at)
            {
                fix.why = Some(format!("{} Nothing was changed.", results[at].summary));
            } else {
                let dead = state == Some(LeaseState::Dead);
                let taken = (|| -> Result<data_dir_lease_rs::Lease, String> {
                    if let (true, Some(holder)) = (dead, &holder) {
                        backup
                            .copy(
                                "lease",
                                &holder.path,
                                Some("the lease a dead process left, before it was retired"),
                            )
                            .map_err(|error| error.to_string())?;
                    }
                    let leases = leases
                        .as_ref()
                        .ok_or("the lease is not ported to this platform")?;
                    leases
                        .acquire(data_dir, &AcquireOptions::default())
                        .map_err(|error| error.to_string())
                })();
                match taken {
                    Ok(lease) => {
                        held = Some(lease);
                        if let (true, Some(at)) = (dead, lease_at) {
                            let result = &mut results[at];
                            result.status = ResultStatus::Fixed;
                            result.fixable = false;
                            result.repaired = Some(true);
                            result.fixed =
                                Some(format!("Retired the lease process {holder_pid} left."));
                        }
                    }
                    Err(error) => {
                        fix.why = Some(format!(
                            "The data folder's lease could not be taken ({}). Nothing was changed.",
                            error_text(&error)
                        ));
                    }
                }
            }
        }
        if fix.why.is_none() {
            fix.ran = true;
            for (at, check) in checks.iter().enumerate() {
                let check = check.as_ref();
                if check.id() == "lease" || !wants_fix(check, &findings[at]) {
                    continue;
                }
                let again = Context {
                    earlier: Some(&findings[at]),
                    ..ctx_copy(&ctx)
                };
                let fresh = look(check, &again);
                if !wants_fix(check, &fresh) {
                    results[at] = result_of(check, &fresh);
                    continue;
                }
                let did = match check.fix(&ctx, &fresh, &mut backup) {
                    Ok(did) => did,
                    Err(error) => {
                        let mut result = result_of(check, &fresh);
                        result.status = ResultStatus::Failed;
                        result.summary =
                            format!("{} The fix failed: {}", fresh.summary, error_text(&error));
                        results[at] = result;
                        continue;
                    }
                };
                let after = look(check, &again);
                // A repair is counted only when the look after it finds the repairable part gone: all fine, or
                // what is left is not repairable. A fix that changed nothing is not one, nor one whose look after
                // it failed.
                let repaired = fresh.fixable
                    && !after.failed
                    && (after.status == Status::Ok || !after.fixable);
                let mut result = if after.status == Status::Ok {
                    let mut result = result_of(check, &fresh);
                    result.status = ResultStatus::Fixed;
                    result.fixable = false;
                    result
                } else {
                    result_of(check, &after)
                };
                result.fixed = Some(did);
                result.repaired = Some(repaired);
                results[at] = result;
            }
            if let Some(lease) = held.take() {
                let _ = lease.release();
            }
        }
        if let Some(lease) = held {
            let _ = lease.release();
        }
    }

    let problems = results
        .iter()
        .filter(|result| matches!(result.status, ResultStatus::Problem | ResultStatus::Failed))
        .count();
    DoctorReport {
        data_dir: data_dir.to_owned(),
        version: options.version.to_owned(),
        at: iso(now()),
        fix,
        backup: backup.path().map(str::to_owned),
        counts: Counts {
            checked: results.len(),
            problems,
            fixed: results
                .iter()
                .filter(|result| result.repaired == Some(true))
                .count(),
            blocking: results.iter().filter(|result| result.blocking).count(),
        },
        checks: results,
    }
}

/// `{ ...ctx }`.
fn ctx_copy<'a>(ctx: &Context<'a>) -> Context<'a> {
    Context {
        data_dir: ctx.data_dir,
        version: ctx.version,
        mode: ctx.mode,
        now: ctx.now,
        started_at: ctx.started_at,
        pid: ctx.pid,
        pid_alive: ctx.pid_alive,
        describe_lease: ctx.describe_lease,
        own_engine_run: ctx.own_engine_run,
        earlier: ctx.earlier,
    }
}

/// `reportLines`: one line per check that is not simply ok, for a log.
pub fn report_lines(report: &DoctorReport) -> Vec<String> {
    let mut lines: Vec<String> = report
        .checks
        .iter()
        .filter(|result| result.status != ResultStatus::Ok)
        .map(|result| {
            if result.status == ResultStatus::Fixed {
                format!(
                    "{}: {} Fixed: {}",
                    result.id,
                    result.summary,
                    result.fixed.as_deref().unwrap_or("undefined")
                )
            } else {
                format!(
                    "{}: {}{}{}",
                    result.id,
                    result.summary,
                    result
                        .fixed
                        .as_ref()
                        .map_or_else(String::new, |fixed| format!(" ({fixed})")),
                    result
                        .instruction
                        .as_ref()
                        .map_or_else(String::new, |instruction| format!(" {instruction}")),
                )
            }
        })
        .collect();
    if let (true, false, Some(why)) = (report.fix.asked, report.fix.ran, &report.fix.why) {
        lines.push(format!("no fixes ran: {why}"));
    }
    lines
}
