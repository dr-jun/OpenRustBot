//! The doctor from the command line, one JSON answer: what `scripts/doctor-diff.sh` runs beside the
//! original's doctor on copies of the same data folders. A test tool, not part of the app.
//!
//!   doctor run <dir> --mode start|command [--fix] --version V --now MS
//!   doctor start <dir> --version V --now MS

use doctor_rs::command::data_doctor_outcome;
use doctor_rs::{Mode, RunOptions, doctor_at_start, report_lines, run_doctor};
use serde_json::{Value, json};

fn main() {
    doctor_rs::process_started();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| {
        arguments
            .iter()
            .position(|argument| argument == name)
            .and_then(|at| arguments.get(at + 1))
            .cloned()
    };
    let (Some(command), Some(directory)) = (arguments.first(), arguments.get(1)) else {
        eprintln!(
            "usage: doctor <run|start> <dir> [--mode start|command] [--fix] --version V --now MS"
        );
        std::process::exit(2);
    };
    let version = flag("--version").unwrap_or_else(|| "0.1.177".to_owned());
    let fixed_now: Option<f64> = flag("--now").and_then(|ms| ms.parse().ok());
    let now = move || {
        fixed_now.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0.0, |since| since.as_millis() as f64)
        })
    };
    let mode = if flag("--mode").as_deref() == Some("start") {
        Mode::Start
    } else {
        Mode::Command
    };
    let mut options = RunOptions::new(
        directory,
        &version,
        mode,
        arguments.iter().any(|argument| argument == "--fix"),
    );
    options.now = Some(&now);
    match command.as_str() {
        "run" => {
            let report = run_doctor(options);
            let outcome = data_doctor_outcome(&report);
            let mut result = json!({ "ok": outcome.ok });
            if let (Value::Object(result), Value::Object(fields)) = (&mut result, report.to_json())
            {
                result.extend(fields);
            }
            println!(
                "{}",
                json!({ "report": report.to_json(), "lines": report_lines(&report), "result": result, "human": outcome.human, "exitCode": outcome.exit_code })
            );
        }
        "start" => {
            let mut log = Vec::new();
            let summary = doctor_at_start(options, &mut |line| log.push(line.to_owned()));
            println!(
                "{}",
                json!({ "summary": summary.map(|summary| summary.to_json()), "log": log })
            );
        }
        _ => {
            eprintln!("doctor: unknown command {command}");
            std::process::exit(2);
        }
    }
}
