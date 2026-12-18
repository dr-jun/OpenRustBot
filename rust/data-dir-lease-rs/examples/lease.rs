//! The lease from the command line, one JSON answer per line: what `scripts/lease-interop.sh` runs
//! beside the original module to compare the two on the same directories. A test tool, not part of
//! the app.
//!
//!   lease acquire <dir> [--legacy <dir>] [--hold]
//!   lease acquire-for-process <dir> [--hold]     the capability, if any, is read from the environment
//!   lease describe <dir>
//!   lease clear-other-machines <dir>
//!   lease clear-earlier-run <dir>
//!   lease pure                                   stdin: [[function, ...arguments], ...]
//!
//! With `--hold` the process keeps the lease and reads commands from stdin: `release`, `delegate`
//! (prints the variable for a utility server), `exit` (leaves without releasing, as a crash does).

use std::collections::HashMap;
use std::io::BufRead;

use data_dir_lease_rs::host::{
    in_mac_synced_folder, mac_mount_is_local, parse_wmi_date_time, tasklist_lists_pid,
    windows_creation_fits_lease,
};
use data_dir_lease_rs::{AcquireOptions, CHILD_LEASE_ENV, Lease, LeaseError, Leases};
use serde_json::{Value, json};

fn refused(error: &LeaseError) -> Value {
    json!({ "ok": false, "error": error.message() })
}

fn hold(lease: &Lease) {
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        match line.trim() {
            "release" => match lease.release() {
                Ok(released) => println!("{}", json!({ "ok": true, "released": released })),
                Err(error) => println!("{}", refused(&error)),
            },
            "delegate" => match lease.utility_server_lease_environment() {
                Ok(Some((name, value))) => {
                    println!("{}", json!({ "ok": true, "env": { name: value } }))
                }
                Ok(None) => println!("{}", json!({ "ok": true, "env": null })),
                Err(error) => println!("{}", refused(&error)),
            },
            "exit" => return,
            _ => println!("{}", json!({ "ok": false, "error": "unknown command" })),
        }
    }
}

fn acquired(outcome: Result<Lease, LeaseError>, holding: bool) {
    match outcome {
        Ok(lease) => {
            println!(
                "{}",
                json!({ "ok": true, "ownerPid": lease.owner_pid(), "delegated": lease.delegated(), "path": lease.path() })
            );
            if holding {
                hold(&lease);
            }
        }
        Err(error) => println!("{}", refused(&error)),
    }
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64()
}

/// One call of a pure function of the original, by its original name.
fn pure(call: &[Value]) -> Value {
    let text = |at: usize| call.get(at).and_then(Value::as_str).unwrap_or_default();
    match text(0) {
        "macMountIsLocal" => json!(mac_mount_is_local(text(1), text(2))),
        "inMacSyncedFolder" => json!(in_mac_synced_folder(text(1), text(2))),
        "tasklistListsPid" => json!(tasklist_lists_pid(text(1))),
        "windowsCreationFitsLease" => json!(windows_creation_fits_lease(
            call.get(1).and_then(number),
            call.get(2).and_then(number).unwrap_or(0.0)
        )),
        "parseWmiDateTime" => json!(parse_wmi_date_time(text(1))),
        _ => Value::Null,
    }
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let (Some(command), directory) = (arguments.first(), arguments.get(1)) else {
        eprintln!(
            "usage: lease <acquire|acquire-for-process|describe|clear-other-machines|clear-earlier-run|pure> [dir] [--legacy <dir>] [--hold]"
        );
        std::process::exit(2);
    };
    let holding = arguments.iter().any(|argument| argument == "--hold");
    let legacy = arguments
        .iter()
        .position(|argument| argument == "--legacy")
        .and_then(|at| arguments.get(at + 1))
        .cloned();
    let leases = Leases::system();
    let directory = directory.map(String::as_str).unwrap_or_default();
    match command.as_str() {
        "acquire" => acquired(
            leases.acquire(
                directory,
                &AcquireOptions {
                    legacy_data_dir: legacy,
                },
            ),
            holding,
        ),
        "acquire-for-process" => {
            let mut environment: HashMap<String, String> = std::env::vars().collect();
            let outcome = leases.acquire_for_process(directory, &mut environment);
            assert!(!environment.contains_key(CHILD_LEASE_ENV));
            acquired(outcome, holding);
        }
        "describe" => match leases.describe(directory) {
            Ok(description) => {
                let mut answer =
                    json!({ "state": description.state.as_str(), "path": description.path });
                if let Some(holder) = description.holder {
                    answer["pid"] = json!(holder.pid);
                    answer["host"] = json!(holder.host);
                    answer["createdAt"] = json!(holder.created_at);
                }
                println!("{answer}");
            }
            Err(error) => println!("{}", refused(&error)),
        },
        "clear-other-machines" | "clear-earlier-run" => {
            let cleared = if command == "clear-other-machines" {
                leases.clear_records_from_other_machines(directory)
            } else {
                leases.clear_records_from_earlier_run_of_this_container(directory)
            };
            match cleared {
                Ok(cleared) => println!(
                    "{}",
                    Value::Array(cleared.iter().map(|record| json!({ "path": record.path, "host": record.host, "pid": record.pid })).collect())
                ),
                Err(error) => println!("{}", refused(&error)),
            }
        }
        "pure" => {
            let mut input = String::new();
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                input.push_str(&line);
                input.push('\n');
            }
            let calls: Vec<Vec<Value>> = serde_json::from_str(&input).unwrap_or_default();
            println!(
                "{}",
                Value::Array(calls.iter().map(|call| pure(call)).collect())
            );
        }
        _ => {
            eprintln!("lease: unknown command {command}");
            std::process::exit(2);
        }
    }
}
