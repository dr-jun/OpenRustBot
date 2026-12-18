//! Port of `server/decision-log.ts`: append-only monthly authorization & question-card decision
//! log under `<data_dir>/decisions/YYYY-MM.ndjson` (`0o700` dir, `0o600` file, secret-redacted).
//!
//! Fire-and-forget: disk errors never abort a turn or card flow.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use crate::js::{Obj, iso, now_ms, stringify_raw};
use crate::tools::redact_secrets;

const DIR: &str = "decisions";

#[derive(Debug, Clone)]
pub struct DecisionRowInput {
    pub thread_id: String,
    pub request_id: Option<String>,
    pub bot_id: Option<String>,
    pub bot_name: Option<String>,
    pub tool: Option<String>,
    pub summary: Option<String>,
    pub decision: &'static str,
    pub source: &'static str,
    pub rule: Option<String>,
    pub origin: Option<&'static str>,
    pub unattended: Option<bool>,
    pub actor: Option<Value>,
}

fn write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// `<data_dir>/decisions/YYYY-MM.ndjson` for a UTC ISO timestamp (`at`).
pub fn decision_file_for_iso(data_dir: &Path, iso_at: &str) -> PathBuf {
    let month = iso_at.get(..7).unwrap_or("1970-01");
    data_dir.join(DIR).join(format!("{month}.ndjson"))
}

/// Append one redacted decision row (`server/decision-log.ts:114-141`).
///
/// Key order matches `{ at, threadId, requestId, botId, botName, tool, summary, decision, source,
/// origin?, unattended? }`, omitting absent optional fields.
pub fn append_decision(data_dir: &Path, row: DecisionRowInput) {
    let at = iso(now_ms());
    let mut record = Obj::new();
    record.insert("at".to_owned(), Value::String(at.clone()));
    record.insert("threadId".to_owned(), Value::String(row.thread_id));
    if let Some(request_id) = row.request_id {
        record.insert("requestId".to_owned(), Value::String(request_id));
    }
    if let Some(bot_id) = row.bot_id {
        record.insert("botId".to_owned(), Value::String(bot_id));
    }
    if let Some(bot_name) = row.bot_name {
        record.insert("botName".to_owned(), Value::String(bot_name));
    }
    if let Some(tool) = row.tool {
        record.insert("tool".to_owned(), Value::String(tool));
    }
    if let Some(summary) = row.summary {
        record.insert("summary".to_owned(), Value::String(summary));
    }
    record.insert(
        "decision".to_owned(),
        Value::String(row.decision.to_owned()),
    );
    record.insert("source".to_owned(), Value::String(row.source.to_owned()));
    if let Some(rule) = row.rule {
        record.insert("rule".to_owned(), Value::String(rule));
    }
    if let Some(origin) = row.origin {
        record.insert("origin".to_owned(), Value::String(origin.to_owned()));
    }
    if let Some(true) = row.unattended {
        record.insert("unattended".to_owned(), Value::Bool(true));
    }
    if let Some(actor) = row.actor {
        record.insert("actor".to_owned(), actor);
    }

    let redacted = redact_secrets(&Value::Object(record), 0);
    let line = format!("{}\n", stringify_raw(&redacted));
    let dir = data_dir.join(DIR);
    let file = decision_file_for_iso(data_dir, &at);

    let _guard = write_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _ = ensure_private_dir(&dir);
    let _ = append_private_line(&file, line.as_bytes());
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if !dir.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

fn append_private_line(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_private_redacted_monthly_ndjson_with_expected_key_order() {
        let dir = std::env::temp_dir().join(format!("orb-decisions-test-{}", crate::js::new_id()));
        fs::create_dir_all(&dir).unwrap();
        append_decision(
            &dir,
            DecisionRowInput {
                thread_id: "t-1".into(),
                request_id: Some("r-1".into()),
                bot_id: Some("b-1".into()),
                bot_name: Some("Alpha".into()),
                tool: Some("ask_user".into()),
                summary: Some("Pick token=abcdefgh12345678?".into()),
                decision: "card-shown",
                source: "question",
                rule: None,
                origin: None,
                unattended: None,
                actor: None,
            },
        );
        let dec_dir = dir.join("decisions");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dec_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        let entries: Vec<_> = fs::read_dir(&dec_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&entries[0]).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let raw = fs::read_to_string(&entries[0]).unwrap();
        let line = raw.trim_end_matches('\n');
        let parsed: Value = serde_json::from_str(line).unwrap();
        let keys: Vec<&str> = parsed
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "at",
                "threadId",
                "requestId",
                "botId",
                "botName",
                "tool",
                "summary",
                "decision",
                "source"
            ]
        );
        assert_eq!(parsed["summary"], "Pick token=«redacted 16 chars»?");
        let _ = fs::remove_dir_all(&dir);
    }
}
