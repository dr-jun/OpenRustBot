//! Pure-Rust engine hook helper subcommand (`launch-isolated-server omb-hook`), porting
//! `server/hooks/omb-hook.ts` without invoking Node.
//!
//! Reads the hook JSON from stdin (capped at 1 MiB), reads the current turn's bearer from
//! `OMB_HOOK_TOKEN_FILE`, POSTs `{ event, payload }` to `${OMB_HOOK_URL}/api/internal/hook`
//! (loopback `http(s)://127.0.0.1[:port]` only, redirects disabled, proxy disabled), and writes
//! either `{"hookSpecificOutput":...}` or plain-text `context` (on `SessionStart` /
//! `UserPromptSubmit`) to stdout. Always exits with status 0 and writes nothing to stderr.

use std::io::{Read, Write};
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Map, Value};

const MAX_INPUT_BYTES: usize = 1024 * 1024;
const MAX_BUDGET_MS: f64 = 4_000.0;

fn budget_ms() -> u64 {
    let ms = std::env::var("OMB_HOOK_TIMEOUT_MS")
        .ok()
        .and_then(|raw| openmausbot_runtime::js::to_number(&raw))
        .filter(|n| n.is_finite() && *n > 0.0)
        .map_or(MAX_BUDGET_MS, |n| n.min(MAX_BUDGET_MS));
    ms.max(1.0).ceil() as u64
}

fn is_loopback_hook_url(url: &str) -> bool {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"^https?://127\.0\.0\.1(:[0-9]+)?$").expect("hook url regex")
    })
    .is_match(url)
}

fn write_stdout_and_exit(out: Option<&str>) -> ! {
    if let Some(text) = out {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(text.as_bytes());
        let _ = stdout.flush();
    }
    std::process::exit(0);
}

fn read_stdin_bounded() -> Option<String> {
    let stdin = std::io::stdin();
    let mut handle = stdin.lock();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match handle.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() + n > MAX_INPUT_BYTES {
                    return None;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(_) => break,
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Entry point for `<exe> omb-hook`. Always exits with code 0.
pub fn run() -> ! {
    let budget = budget_ms();
    // Hard fuse matching `setTimeout(() => done(), budgetMs)` so the helper never hangs Claude Code.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(budget));
        std::process::exit(0);
    });

    let Some(raw) = read_stdin_bounded() else {
        write_stdout_and_exit(None);
    };
    let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(&raw) else {
        write_stdout_and_exit(None);
    };
    let event = payload
        .get("hook_event_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let url = std::env::var("OMB_HOOK_URL").unwrap_or_default();
    let token_file = std::env::var("OMB_HOOK_TOKEN_FILE").unwrap_or_default();
    if event.is_empty() || !is_loopback_hook_url(&url) || token_file.is_empty() {
        write_stdout_and_exit(None);
    }
    let Ok(raw_token) = std::fs::read_to_string(&token_file) else {
        write_stdout_and_exit(None);
    };
    let token = openrustbot_server::js::trim(&raw_token).to_owned();
    if token.is_empty() {
        write_stdout_and_exit(None);
    }

    let mut req_obj = Map::new();
    req_obj.insert("event".to_owned(), Value::String(event.clone()));
    req_obj.insert("payload".to_owned(), Value::Object(payload));
    let req_body = openmausbot_runtime::js::stringify(&Value::Object(req_obj));
    let endpoint = format!("{url}/api/internal/hook");
    let fetch_timeout = Duration::from_millis(budget.saturating_sub(300).max(200));

    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        write_stdout_and_exit(None);
    };

    let output: Option<String> = rt.block_on(async move {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(fetch_timeout)
            .build()
            .ok()?;
        let response = client
            .post(&endpoint)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(req_body)
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let text = response.text().await.ok()?;
        let body: Value = serde_json::from_str(&text).ok()?;
        let obj = body.as_object()?;
        if let Some(specific) = obj.get("hookSpecificOutput")
            && (specific.is_object() || specific.is_array())
        {
            let mut out = Map::new();
            out.insert("hookSpecificOutput".to_owned(), specific.clone());
            return Some(openmausbot_runtime::js::stringify(&Value::Object(out)));
        }
        if matches!(event.as_str(), "SessionStart" | "UserPromptSubmit")
            && let Some(context) = obj.get("context").and_then(Value::as_str)
            && !context.is_empty()
        {
            return Some(context.to_owned());
        }
        None
    });

    write_stdout_and_exit(output.as_deref());
}
