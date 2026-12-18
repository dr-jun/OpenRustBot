//! `doctor --data [--fix] [--data-dir DIR] [--json]` (`server/doctor/command.ts`): the doctor on this
//! computer's data folder, without the server. It reports; with `--fix` it applies the safe repairs,
//! only while no server uses the folder.

use crate::types::{DoctorReport, ResultStatus};

/// `EXIT.done` and `EXIT.dataProblems` (`server/headless/args.ts`).
pub const EXIT_DONE: i32 = 0;
pub const EXIT_DATA_PROBLEMS: i32 = 8;

/// `dataDoctorOutcome`: what a person reads, and the exit code.
pub struct Outcome {
    pub ok: bool,
    pub exit_code: i32,
    pub human: Vec<String>,
}

pub fn data_doctor_outcome(report: &DoctorReport) -> Outcome {
    let (problems, fixed) = (report.counts.problems, report.counts.fixed);
    let mut human = vec![format!(
        "Data folder: {} (checked by {})",
        report.data_dir, report.version
    )];
    for result in &report.checks {
        let mark = match result.status {
            ResultStatus::Ok => "ok",
            ResultStatus::Fixed => "fixed",
            ResultStatus::Problem => "PROBLEM",
            ResultStatus::Failed => "FAILED",
        };
        human.push(format!("{mark:<8}{}: {}", result.title, result.summary));
        if let Some(done) = &result.fixed {
            human.push(format!("        done: {done}"));
        }
        if !matches!(result.status, ResultStatus::Ok | ResultStatus::Fixed)
            && let Some(instruction) = &result.instruction
        {
            human.push(format!("        what to do: {instruction}"));
        }
        if result.status == ResultStatus::Problem && result.fixable && !report.fix.ran {
            human.push("        openmausbot doctor --data --fix repairs it".to_owned());
        }
    }
    if let (true, false, Some(why)) = (report.fix.asked, report.fix.ran, &report.fix.why) {
        human.push(format!("No fixes ran: {why}"));
    }
    if let Some(backup) = &report.backup {
        human.push(format!("What was changed was copied to {backup} first."));
    }
    human.push(if problems > 0 {
        format!(
            "{problems} problem{} left{}.",
            if problems == 1 { "" } else { "s" },
            if fixed > 0 {
                format!(", {fixed} fixed")
            } else {
                String::new()
            }
        )
    } else if fixed > 0 {
        format!("All fine now: {fixed} fixed.")
    } else {
        "All fine.".to_owned()
    });
    Outcome {
        ok: problems == 0,
        exit_code: if problems > 0 {
            EXIT_DATA_PROBLEMS
        } else {
            EXIT_DONE
        },
        human,
    }
}
