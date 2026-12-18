//! A stand-in for `git` on the PATH of the checkpoints comparison (`scripts/checkpoints-diff.mjs`):
//! it writes down each call (arguments, folder, the `GIT_` environment, the input of
//! `update-ref --stdin`), optionally fixes the commit dates so both sides make the same commit ids,
//! optionally fails, floods or hangs a call the comparison names, and then runs the real git.
//! A test tool: no part of the product.
//!
//!   CKPT_SHIM_REAL_GIT   the real git (required)
//!   CKPT_SHIM_LOG        the file each call is appended to as one JSON line
//!   CKPT_SHIM_DATES      set: the author and committer dates are fixed
//!   CKPT_SHIM_FAULTS     a JSON file of rules, read at each call:
//!                        [{ "when": "<subcommand>", "has": "<argument>"?, "once": "<marker file>"?,
//!                           "action": "fail" | "flood" | "hang", "stderr": "...", "ms": 1000 }]

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio, exit};

use serde_json::{Value, json};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let real = std::env::var("CKPT_SHIM_REAL_GIT").unwrap_or_else(|_| {
        eprintln!("git shim: CKPT_SHIM_REAL_GIT is not set");
        exit(2)
    });
    let piped = args.iter().any(|arg| arg == "--stdin");
    let mut input = Vec::new();
    if piped {
        let _ = std::io::stdin().read_to_end(&mut input);
    }
    if let Ok(log) = std::env::var("CKPT_SHIM_LOG") {
        let mut env: Vec<(String, String)> = std::env::vars()
            .filter(|(name, _)| name.starts_with("GIT_"))
            .collect();
        env.sort();
        let line = json!({
            "argv": args,
            "cwd": std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_default(),
            "env": env.into_iter().map(|(name, value)| (name, Value::String(value))).collect::<serde_json::Map<String, Value>>(),
            "stdin": if piped { Value::String(String::from_utf8_lossy(&input).into_owned()) } else { Value::Null },
        });
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(log)
        {
            let _ = file.write_all(format!("{line}\n").as_bytes());
        }
    }
    let faults: Vec<Value> = std::env::var("CKPT_SHIM_FAULTS")
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    for rule in &faults {
        if rule["when"].as_str() != args.first().map(String::as_str) {
            continue;
        }
        if let Some(has) = rule["has"].as_str()
            && !args.iter().any(|arg| arg == has)
        {
            continue;
        }
        if let Some(once) = rule["once"].as_str() {
            if std::path::Path::new(once).exists() {
                continue;
            }
            let _ = std::fs::write(once, "");
        }
        match rule["action"].as_str() {
            Some("fail") => {
                eprintln!(
                    "{}",
                    rule["stderr"]
                        .as_str()
                        .unwrap_or("fatal: the shim failed this call")
                );
                exit(rule["code"].as_i64().unwrap_or(1) as i32);
            }
            Some("flood") => {
                let chunk = vec![b'x'; 1 << 20];
                let mut out = std::io::stdout();
                for _ in 0..18 {
                    if out.write_all(&chunk).is_err() {
                        break;
                    }
                }
                // Until the caller stops it for writing too much.
                std::thread::sleep(std::time::Duration::from_secs(30));
                exit(0);
            }
            Some("hang") => {
                std::thread::sleep(std::time::Duration::from_millis(
                    rule["ms"].as_u64().unwrap_or(1_000),
                ));
            }
            _ => {}
        }
    }
    let mut git = Command::new(real);
    git.args(&args);
    if std::env::var_os("CKPT_SHIM_DATES").is_some() {
        git.env("GIT_AUTHOR_DATE", "1700000000 +0000");
        git.env("GIT_COMMITTER_DATE", "1700000000 +0000");
    }
    if !piped {
        let failed = git.exec();
        eprintln!("git shim: {failed}");
        exit(127);
    }
    let mut child = git.stdin(Stdio::piped()).spawn().unwrap_or_else(|err| {
        eprintln!("git shim: {err}");
        exit(127)
    });
    if let Some(mut pipe) = child.stdin.take() {
        let _ = pipe.write_all(&input);
    }
    exit(
        child
            .wait()
            .ok()
            .and_then(|status| status.code())
            .unwrap_or(1),
    );
}
