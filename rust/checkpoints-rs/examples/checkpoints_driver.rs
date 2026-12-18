//! The port's side of the checkpoints comparison (`scripts/checkpoints-diff.mjs`): one request per
//! line on standard input, one answer per line on standard output, in the commands and shapes of
//! `scripts/checkpoints-original.mjs`, which does the same with the original module.
//! A test tool: no part of the product.
//!
//!   OMB_DATA_DIR=<dir> checkpoints_driver
//!   CKPT_PORT_MUTATE=1   one exclude rule is dropped: the comparison's control that must fail

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use checkpoints_rs::{Checkpoints, Options, StopSignal, refusal_reason};
use futures_util::future::{BoxFuture, FutureExt, join_all};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

struct Driver {
    checkpoints: Checkpoints,
    signals: Mutex<HashMap<String, StopSignal>>,
}

impl Driver {
    fn signal(&self, request: &Value) -> Option<StopSignal> {
        let name = request["signal"].as_str()?;
        let signal = self
            .signals
            .lock()
            .unwrap()
            .entry(name.to_owned())
            .or_default()
            .clone();
        if let Some(after) = request["abortAfterMs"].as_u64() {
            let later = signal.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(after)).await;
                later.abort();
            });
        }
        Some(signal)
    }

    fn run<'a>(&'a self, request: &'a Value) -> BoxFuture<'a, Value> {
        async move {
            let text = |name: &str| request[name].as_str().unwrap_or("").to_owned();
            let (bot, cwd) = (text("bot"), text("cwd"));
            let signal = self.signal(request);
            match request["op"].as_str().unwrap_or("") {
                "refusal" => json!(refusal_reason(&cwd)),
                "snapshot" => json!(
                    self.checkpoints
                        .snapshot(&bot, &cwd, &text("label"), signal.as_ref(), request["pin"].as_str())
                        .await
                ),
                "prime" => json!(self.checkpoints.prime(&bot, &cwd, signal.as_ref()).await),
                "diff" => match self
                    .checkpoints
                    .diff_working_tree(&bot, &cwd, &text("from"), signal.as_ref())
                    .await
                {
                    Some(diff) => json!({ "changed": diff.changed, "added": diff.added, "deleted": diff.deleted }),
                    None => Value::Null,
                },
                "release" => {
                    self.checkpoints.release(&bot, &cwd, &text("pin")).await;
                    Value::Null
                }
                "quiet" => {
                    self.checkpoints.quiet(&bot).await;
                    Value::Null
                }
                "stopCollections" => {
                    self.checkpoints.stop_collections();
                    Value::Null
                }
                "abort" => {
                    if let Some(signal) = signal {
                        signal.abort();
                    }
                    Value::Null
                }
                "constants" => json!({
                    "CHECKPOINTS_DIR": self.checkpoints.checkpoints_dir(),
                    "GC_EVERY_COMMITS": checkpoints_rs::GC_EVERY_COMMITS,
                    "FAILURES_BEFORE_OFF": checkpoints_rs::FAILURES_BEFORE_OFF,
                }),
                "parallel" => {
                    let requests = request["ops"].as_array().cloned().unwrap_or_default();
                    let results = join_all(requests.iter().map(|one| self.run(one))).await;
                    Value::Array(results)
                }
                other => json!({ "unknownOp": other }),
            }
        }
        .boxed()
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let data_dir = std::env::var("OMB_DATA_DIR").expect("OMB_DATA_DIR");
    let warnings: Arc<Mutex<Vec<String>>> = Arc::default();
    let mut options = Options::new(&data_dir);
    let sink = warnings.clone();
    options.warn = Arc::new(move |line| sink.lock().unwrap().push(line.to_owned()));
    if std::env::var_os("CKPT_PORT_MUTATE").is_some() {
        options.excludes = options.excludes.replace("*.pem\n", "");
    }
    let driver = Driver {
        checkpoints: Checkpoints::with_options(options),
        signals: Mutex::default(),
    };
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let result = driver.run(&request).await;
        let warned: Vec<String> = std::mem::take(&mut *warnings.lock().unwrap());
        println!(
            "{}",
            json!({ "id": request["id"], "result": result, "warnings": warned })
        );
    }
}
