//! Claude engine hooks, token files, tool-result spilling, shell timeout hints, and hook ingest
//! (`server/drivers/claude-hooks.ts`, `server/drivers/claude.ts:408-411,1168-1192`,
//! `server/tool-result-spill.ts`, `server/shell-timeout-hint.ts`, `server/fresh-start.ts`,
//! `server/index.ts:5393-5437`).

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::digest::{digest_completed_late, digest_prompt_line};
use crate::internal_cap::js_string_value;
use crate::js::{Obj, get, get_str, now_ms, obj, slice_utf16, stringify_pretty_raw, utf16_len};
use crate::redact::redact_secrets_in_text;
use crate::store::Res;
use crate::turn::App;

/// `TOOL_RESULT_SPILL_MAX` (`server/index.ts:5394`): 512 KiB in UTF-16 code units.
pub const TOOL_RESULT_SPILL_MAX: usize = 512 * 1024;

/// `DIGESTS_AFTER_COMPACTION` (`server/index.ts:5396`).
pub const DIGESTS_AFTER_COMPACTION: usize = 2;

/// `BASH_MAX_TIMEOUT_TEXT` (`server/system-prompt.ts:287`).
pub const BASH_MAX_TIMEOUT_TEXT: &str =
    "86400000, which is 1440 minutes, unless a lower limit is set here";

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// POSIX single-quote escaping (`shellQuote`, `server/drivers/claude-hooks.ts:5`).
fn shell_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// `claudeHookSettings` (`server/drivers/claude-hooks.ts:10-21`) built for a pure-Rust subcommand
/// (`<exe> <subcommand>`, e.g. `launch-isolated-server omb-hook`).
///
/// Key order matches the original verbatim:
/// - Top-level: `PostToolUse`, `PostToolUseFailure`, `PreCompact`, `SessionStart`.
/// - `PostToolUse` hook object: `type`, `command`, (`args` on Windows), `timeout: 60`, `async: true`.
/// - Other hook objects: `type`, `command`, (`args` on Windows), `timeout: 5`.
pub fn claude_hook_settings(helper_exe: &Path, subcommand: &str, windows: bool) -> Obj {
    let exe_str = helper_exe.to_string_lossy();
    let base_hook = |timeout: i64, is_async: bool| -> Value {
        let mut h = Obj::new();
        h.insert("type".into(), Value::String("command".to_owned()));
        if windows {
            h.insert(
                "command".into(),
                Value::String(exe_str.clone().into_owned()),
            );
            h.insert("args".into(), json!([subcommand]));
        } else {
            h.insert(
                "command".into(),
                Value::String(format!(
                    "{} {}",
                    shell_quote(&exe_str),
                    shell_quote(subcommand)
                )),
            );
        }
        h.insert("timeout".into(), Value::from(timeout));
        if is_async {
            h.insert("async".into(), Value::Bool(true));
        }
        Value::Object(h)
    };
    let entry = |matcher: &str, hook: Value| -> Value {
        let mut m = Obj::new();
        m.insert("matcher".into(), Value::String(matcher.to_owned()));
        m.insert("hooks".into(), Value::Array(vec![hook]));
        Value::Array(vec![Value::Object(m)])
    };

    let mut hooks = Obj::new();
    hooks.insert("PostToolUse".into(), entry("", base_hook(60, true)));
    hooks.insert(
        "PostToolUseFailure".into(),
        entry("Bash", base_hook(5, false)),
    );
    hooks.insert("PreCompact".into(), entry("", base_hook(5, false)));
    hooks.insert("SessionStart".into(), entry("compact", base_hook(5, false)));
    hooks
}

/// `hookTokenFile` (`server/drivers/claude.ts:408-411`):
/// `<data_dir>/hook-tokens/<sha256("${botId}\0${threadId}")[..24]>/token`.
pub fn hook_token_file(data_dir: &Path, thread_id: &str, bot_id: &str) -> PathBuf {
    let digest = sha256_hex(&format!("{bot_id}\0{thread_id}"));
    data_dir
        .join("hook-tokens")
        .join(&digest[..24])
        .join("token")
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|e| format!("could not create private dir {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// `holdsExactly` (`server/atomic.ts:10-24`): checks that `path` is a non-symlink regular file
/// containing `content` byte-for-byte without blocking on a FIFO.
fn holds_exactly(path: &Path, content: &str) -> bool {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // `<sys/fcntl.h>`: O_NOFOLLOW = 0x0100, O_NONBLOCK = 0x0004.
        opts.custom_flags(0x0100 | 0x0004);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Linux generic `O_NOFOLLOW | O_NONBLOCK`.
        opts.custom_flags(0o400000 | 0o4000);
    }
    let Ok(mut file) = opts.open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() != content.len() as u64 {
        return false;
    }
    let mut buf = Vec::with_capacity(content.len() + 1);
    if file.read_to_end(&mut buf).is_err() {
        return false;
    }
    buf == content.as_bytes()
}

/// Atomic write (`0o600`, no fsync) matching `writeAtomicSync(path, content, { fsync: false })`.
fn write_atomic_private(path: &Path, content: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("path has no parent: {}", path.display()))?;
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let nonce = crate::js::new_id();
    let tmp = parent.join(format!(".{name}.{}.{nonce}.tmp", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file: File = opts
        .open(&tmp)
        .map_err(|e| format!("could not create temp file {}: {e}", tmp.display()))?;
    let write_res = file.write_all(content.as_bytes());
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("could not write {}: {err}", tmp.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "could not rename temp file to {}: {err}",
            path.display()
        ));
    }
    Ok(())
}

/// Writes the per-thread hook token file (`0o700` dirs, `0o600` file, atomic without fsync),
/// skipping the rewrite when the file already holds the exact bearer
/// (`writeFileIfChangedSync(tokenFile, hooks.token, { fsync: false })`, `server/drivers/claude.ts:1244`).
pub fn write_hook_token_if_changed(path: &Path, token: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        if let Some(root) = dir.parent() {
            ensure_private_dir(root)?;
        }
        ensure_private_dir(dir)?;
    }
    if holds_exactly(path, token) {
        return Ok(());
    }
    write_atomic_private(path, token)
}

/// `spillToolResult` (`server/tool-result-spill.ts`): writes `text` (bounded to `max_utf16` UTF-16
/// code units, appending `\n[… N more characters omitted]` when truncated) to
/// `<dir>/<sha256(key)>.txt` (`0o700` dir, `0o600` atomic file).
/// Returns `true` when the complete text fit without truncation, `false` when truncated.
pub fn spill_tool_result(
    dir: &Path,
    key: &str,
    text: &str,
    max_utf16: usize,
) -> Result<bool, String> {
    if let Some(root) = dir.parent() {
        ensure_private_dir(root)?;
    }
    ensure_private_dir(dir)?;
    let total = utf16_len(text);
    let truncated = total > max_utf16;
    let body = if truncated {
        let omitted = total - max_utf16;
        format!(
            "{}\n[… {omitted} more characters omitted]",
            slice_utf16(text, 0, max_utf16)
        )
    } else {
        text.to_owned()
    };
    let file = dir.join(format!("{}.txt", sha256_hex(key)));
    write_atomic_private(&file, &body)?;
    Ok(!truncated)
}

/// `shellTimeoutHint` (`server/shell-timeout-hint.ts:7-17`).
pub fn shell_timeout_hint(
    tool_name: Option<&str>,
    tool_input: Option<&Value>,
    error: Option<&str>,
) -> Option<String> {
    static TIMED_OUT: OnceLock<regex::Regex> = OnceLock::new();
    static DISK_SCAN: OnceLock<regex::Regex> = OnceLock::new();
    if tool_name != Some("Bash") {
        return None;
    }
    let error = error?;
    let timed_out = TIMED_OUT.get_or_init(|| {
        // `\b` is ASCII in the original (`u` without `i`).
        regex::Regex::new(r"(?-u:\b)Command timed out after(?-u:\b)").expect("TIMED_OUT regex")
    });
    if !timed_out.is_match(error) {
        return None;
    }
    let command = tool_input
        .and_then(Value::as_object)
        .and_then(|m| m.get("command"))
        .and_then(Value::as_str);
    let disk_scan = DISK_SCAN.get_or_init(|| {
        // The original's `m` flag: a line starts after `\n`, `\r`, U+2028 or U+2029, and each of them is
        // white space, so the closing `(?:\s|$)` needs no line end of its own.
        let ws = crate::js::WS;
        regex::Regex::new(&format!(
            r"(?:^|[\n\r\x{{2028}}\x{{2029}}]|[;&|(][{ws}]*|(?-u:\b)sudo[{ws}]+)find[{ws}]+/(?:[{ws}]|$)"
        ))
        .expect("DISK_SCAN regex")
    });
    let scan = command.is_some_and(|cmd| disk_scan.is_match(cmd));
    let tail = if scan {
        "Do not search the whole disk: use `mdfind -name <name>` on macOS, or `find` in a specific folder (your workspace, home, /Applications) with -maxdepth.".to_owned()
    } else {
        format!(
            "If it needs longer, rerun it with a larger `timeout` (in milliseconds, up to {BASH_MAX_TIMEOUT_TEXT}) and keep it in the foreground until it exits. Split very long media jobs into shorter pieces."
        )
    };
    Some(format!(
        "That command hit the shell time limit and its output was lost. Do not rerun it the same way. {tail}"
    ))
}

/// `shellTimeoutHookResult` (`server/shell-timeout-hint.ts:19-22`).
pub fn shell_timeout_hook_result(payload: &Obj) -> Value {
    let tool_name = payload.get("tool_name").and_then(Value::as_str);
    let tool_input = payload.get("tool_input");
    let error = payload.get("error").and_then(Value::as_str);
    match shell_timeout_hint(tool_name, tool_input, error) {
        Some(hint) => json!({
            "ok": true,
            "hookSpecificOutput": {
                "hookEventName": "PostToolUseFailure",
                "additionalContext": hint,
            }
        }),
        None => json!({ "ok": true, "ignored": "tool failure without a hint" }),
    }
}

/// `isFreshStart` (`server/fresh-start.ts:6-8`).
pub fn is_fresh_start(message: &Obj) -> bool {
    get_str(message, "kind") == Some("compaction")
        && get(message, "compaction")
            .and_then(Value::as_object)
            .and_then(|c| c.get("fresh"))
            == Some(&Value::Bool(true))
}

/// `sinceFreshStart` (`server/fresh-start.ts:11-13`): everything after the newest fresh-start divider.
pub fn since_fresh_start(path: &[Obj]) -> &[Obj] {
    match path.iter().rposition(is_fresh_start) {
        Some(idx) => &path[idx + 1..],
        None => path,
    }
}

/// Sanitizes `thread_id` for `tool-results/<thread>` (`threadId.replace(/[^\w.-]/g, "_")`,
/// `server/index.ts:5430`).
pub fn sanitize_thread_dir(thread_id: &str) -> String {
    thread_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `ingestEngineHook` (`server/index.ts:5397-5437`).
pub fn ingest_engine_hook(
    app: &App,
    bot_id: &str,
    thread_id: &str,
    body: &Value,
    bearer: Option<&str>,
    turn_ended: bool,
) -> Res<Value> {
    let empty_obj = Obj::new();
    let event = body.as_object().unwrap_or(&empty_obj);
    let name = event.get("event").and_then(Value::as_str).unwrap_or("");
    let payload = event
        .get("payload")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);

    if turn_ended && name != "PostToolUse" {
        let shown = if name.is_empty() { "unknown" } else { name };
        return Ok(json!({ "ok": true, "ignored": format!("{shown} after its turn ended") }));
    }

    if name == "PreCompact" {
        let trigger = if payload.get("trigger").and_then(Value::as_str) == Some("manual") {
            "manual"
        } else {
            "auto"
        };
        let mut store = app.store();
        store.append_message(
            thread_id,
            obj(json!({
                "role": "bot",
                "kind": "activity",
                "tool": { "name": format!("context compaction started ({trigger})"), "ok": true }
            })),
        )?;
        return Ok(json!({ "ok": true }));
    }

    if name == "SessionStart" {
        if payload.get("source").and_then(Value::as_str) != Some("compact") {
            let source = payload
                .get("source")
                .filter(|v| !v.is_null())
                .map(js_string_value)
                .unwrap_or_default();
            return Ok(json!({ "ok": true, "ignored": format!("SessionStart {source}") }));
        }
        let mut store = app.store();
        let fallback_bot_name = store
            .bot(bot_id)
            .and_then(|b| get_str(b, "name"))
            .map(str::to_owned);
        let active = store.active_path(thread_id)?;
        let recent_digests: Vec<Obj> = since_fresh_start(&active)
            .iter()
            .filter(|m| {
                get_str(m, "kind") == Some("digest")
                    && get(m, "digest").and_then(Value::as_object).is_some()
            })
            .cloned()
            .collect();
        let start = recent_digests
            .len()
            .saturating_sub(DIGESTS_AFTER_COMPACTION);
        let digests = &recent_digests[start..];
        let count = digests.len();
        store.append_message(
            thread_id,
            obj(json!({
                "role": "bot",
                "kind": "activity",
                "tool": {
                    "name": format!(
                        "context compacted — re-sent the last {count} digest{}",
                        if count == 1 { "" } else { "s" }
                    ),
                    "ok": true
                }
            })),
        )?;
        if digests.is_empty() {
            return Ok(json!({ "ok": true }));
        }
        let mut lines = Vec::with_capacity(digests.len());
        for m in digests {
            let Some(digest) = get(m, "digest").and_then(Value::as_object) else {
                continue;
            };
            let from_name = get(m, "from")
                .and_then(Value::as_object)
                .and_then(|f| get_str(f, "name"))
                .map(str::to_owned)
                .or_else(|| {
                    get_str(digest, "botId")
                        .and_then(|id| store.bot(id))
                        .and_then(|b| get_str(b, "name"))
                        .map(str::to_owned)
                })
                .or_else(|| fallback_bot_name.clone())
                .unwrap_or_else(|| "the bot".to_owned());
            lines.push(digest_prompt_line(digest, &from_name));
        }
        return Ok(json!({ "ok": true, "context": lines.join("\n") }));
    }

    if name == "PostToolUseFailure" {
        return Ok(shell_timeout_hook_result(payload));
    }

    if name != "PostToolUse" {
        let shown = if name.is_empty() { "unknown" } else { name };
        return Ok(json!({ "ok": true, "ignored": shown }));
    }

    let tool_use_id = payload
        .get("tool_use_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if tool_use_id.is_empty() {
        return Ok(json!({ "ok": true, "ignored": "PostToolUse without tool_use_id" }));
    }
    let Some(response) = payload.get("tool_response") else {
        return Ok(json!({ "ok": true, "ignored": "hook did not include a tool response" }));
    };
    let text = match response {
        Value::String(s) => s.clone(),
        other => stringify_pretty_raw(other),
    };

    let mut store = app.store();
    let rows = store.active_path(thread_id)?;
    let find_tool_row = |turn: &str| -> Option<&Obj> {
        rows.iter().rev().find(|m| {
            get_str(m, "kind") == Some("activity")
                && get_str(m, "turnId") == Some(turn)
                && get(m, "tool")
                    .and_then(Value::as_object)
                    .and_then(|t| get_str(t, "itemId"))
                    == Some(tool_use_id)
        })
    };
    let mut turn_id: Option<String> = if turn_ended {
        None
    } else {
        app.live_turn(thread_id)
    };
    let mut row = turn_id.as_deref().and_then(find_tool_row);
    let late = if row.is_some() {
        None
    } else {
        app.late_turn_for(bearer, thread_id, bot_id, tool_use_id, now_ms())
    };
    if let Some(ref late_turn) = late {
        turn_id = Some(late_turn.clone());
        row = find_tool_row(late_turn);
    }
    let Some(turn_id) = turn_id else {
        return Ok(json!({ "ok": true, "ignored": "tool not observed in this turn" }));
    };
    let Some(row) = row else {
        return Ok(json!({ "ok": true, "ignored": "tool not observed in this turn" }));
    };
    let Some(row_id) = get_str(row, "id").map(str::to_owned) else {
        return Ok(json!({ "ok": true, "ignored": "tool not observed in this turn" }));
    };
    let Some(existing_tool) = get(row, "tool").and_then(Value::as_object).cloned() else {
        return Ok(json!({ "ok": true, "ignored": "tool not observed in this turn" }));
    };

    let key = format!("{thread_id}:{turn_id}:{tool_use_id}");
    if store.command_receipt("hook.ingest", &key)?.is_none() {
        let dir = store
            .data_dir
            .join("tool-results")
            .join(sanitize_thread_dir(thread_id));
        let redacted = redact_secrets_in_text(&text);
        let full_result = spill_tool_result(&dir, &key, &redacted, TOOL_RESULT_SPILL_MAX)?;
        let mut next_tool = existing_tool;
        next_tool.insert("fullResult".into(), Value::Bool(full_result));
        store.patch_message_with_receipt(
            thread_id,
            &row_id,
            obj(json!({ "tool": Value::Object(next_tool) })),
            "hook.ingest",
            &key,
        )?;
    }

    if let Some(late_turn) = late {
        app.late_saved(thread_id, &late_turn, tool_use_id);
        let updated = store.active_path(thread_id)?;
        if let Some((digest_id, digest_obj, digest_text)) =
            digest_completed_late(&updated, &late_turn)
        {
            store.patch_message(
                thread_id,
                &digest_id,
                obj(json!({ "digest": Value::Object(digest_obj), "text": digest_text })),
            )?;
        }
    }

    Ok(json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_hook_settings_matches_exact_structure_and_key_order() {
        let posix = claude_hook_settings(Path::new("/usr/local/bin/orb's"), "omb-hook", false);
        let keys: Vec<&str> = posix.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "PostToolUse",
                "PostToolUseFailure",
                "PreCompact",
                "SessionStart"
            ]
        );
        let post_hook = posix["PostToolUse"][0]["hooks"][0].as_object().unwrap();
        let post_keys: Vec<&str> = post_hook.keys().map(String::as_str).collect();
        assert_eq!(post_keys, vec!["type", "command", "timeout", "async"]);
        assert_eq!(
            post_hook["command"],
            json!("'/usr/local/bin/orb'\\''s' 'omb-hook'")
        );
        assert_eq!(post_hook["timeout"], json!(60));
        assert_eq!(post_hook["async"], json!(true));
        assert_eq!(posix["PostToolUseFailure"][0]["matcher"], json!("Bash"));
        assert_eq!(posix["PreCompact"][0]["matcher"], json!(""));
        assert_eq!(posix["SessionStart"][0]["matcher"], json!("compact"));

        let win = claude_hook_settings(Path::new(r"C:\orb.exe"), "omb-hook", true);
        let win_post = win["PostToolUse"][0]["hooks"][0].as_object().unwrap();
        let win_keys: Vec<&str> = win_post.keys().map(String::as_str).collect();
        assert_eq!(
            win_keys,
            vec!["type", "command", "args", "timeout", "async"]
        );
        assert_eq!(win_post["args"], json!(["omb-hook"]));
    }

    #[test]
    fn hook_token_file_and_write_if_changed_preserve_modes_and_idempotency() {
        let dir = std::env::temp_dir().join(format!("orb-hook-tok-{}", crate::js::new_id()));
        let file = hook_token_file(&dir, "thread-1", "bot-1");
        let expected_digest = &sha256_hex("bot-1\0thread-1")[..24];
        assert_eq!(
            file,
            dir.join("hook-tokens").join(expected_digest).join("token")
        );

        let tok = "a".repeat(48);
        write_hook_token_if_changed(&file, &tok).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), tok);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(file.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // Writing the exact same token skips rewriting; writing a new token updates atomically.
        write_hook_token_if_changed(&file, &tok).unwrap();
        let tok2 = "b".repeat(48);
        write_hook_token_if_changed(&file, &tok2).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), tok2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spill_tool_result_handles_full_and_utf16_truncated_output() {
        let dir = std::env::temp_dir().join(format!("orb-spill-{}", crate::js::new_id()));
        assert!(spill_tool_result(&dir, "k1", "hello", 10).unwrap());
        let f1 = dir.join(format!("{}.txt", sha256_hex("k1")));
        assert_eq!(std::fs::read_to_string(&f1).unwrap(), "hello");

        // Surrogate pair '🚇' counts as 2 UTF-16 code units.
        assert!(!spill_tool_result(&dir, "k2", "a🚇bcde", 4).unwrap());
        let f2 = dir.join(format!("{}.txt", sha256_hex("k2")));
        assert_eq!(
            std::fs::read_to_string(&f2).unwrap(),
            "a🚇b\n[… 3 more characters omitted]"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_timeout_hint_covers_normal_disk_scan_and_non_timeout() {
        let normal = shell_timeout_hook_result(&obj(json!({
            "tool_name": "Bash",
            "tool_input": { "command": "ffmpeg -i a.mp3 b.wav" },
            "error": "Exit code 143\nCommand timed out after 2m 0s"
        })));
        assert_eq!(
            normal["hookSpecificOutput"]["hookEventName"],
            json!("PostToolUseFailure")
        );
        assert!(
            normal["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .contains(BASH_MAX_TIMEOUT_TEXT)
        );

        let scan = shell_timeout_hook_result(&obj(json!({
            "tool_name": "Bash",
            "tool_input": { "command": "echo start; sudo find / -name foo" },
            "error": "Command timed out after 2m"
        })));
        assert!(
            scan["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .contains("mdfind -name")
        );

        let ignored = shell_timeout_hook_result(&obj(json!({
            "tool_name": "Bash",
            "tool_input": { "command": "false" },
            "error": "Exit code 1"
        })));
        assert_eq!(
            ignored,
            json!({ "ok": true, "ignored": "tool failure without a hint" })
        );
    }

    #[test]
    fn since_fresh_start_slices_after_newest_fresh_compaction() {
        let rows = vec![
            obj(json!({ "id": "1", "kind": "digest" })),
            obj(json!({ "id": "2", "kind": "compaction", "compaction": { "fresh": true } })),
            obj(json!({ "id": "3", "kind": "compaction", "engineCompaction": true })),
            obj(json!({ "id": "4", "kind": "digest" })),
        ];
        let sliced = since_fresh_start(&rows);
        assert_eq!(sliced.len(), 2);
        assert_eq!(get_str(&sliced[0], "id"), Some("3"));
        assert_eq!(get_str(&sliced[1], "id"), Some("4"));
    }

    #[test]
    fn matches_every_recorded_b2_1_oracle_case() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("data")
            .join("launch-cases.json");
        let rec: Value =
            serde_json::from_str(&std::fs::read_to_string(path).expect("launch-cases.json"))
                .expect("valid JSON");

        assert_eq!(
            rec["constants"]["bashMaxTimeoutText"].as_str(),
            Some(BASH_MAX_TIMEOUT_TEXT)
        );

        for c in rec["hookSettingsCases"].as_array().unwrap() {
            let exe = c["exe"].as_str().unwrap();
            let arg = c["arg"].as_str().unwrap();
            let win = c["win"].as_bool().unwrap();
            let got = claude_hook_settings(Path::new(exe), arg, win);
            assert_eq!(
                crate::js::stringify_raw(&Value::Object(got)),
                crate::js::stringify_raw(&c["out"]),
                "claudeHookSettings mismatch for exe={exe} win={win}"
            );
        }

        for c in rec["shellTimeoutCases"].as_array().unwrap() {
            let payload = c["payload"].as_object().unwrap();
            let got = shell_timeout_hook_result(payload);
            assert_eq!(
                crate::js::stringify_raw(&got),
                crate::js::stringify_raw(&c["out"]),
                "shellTimeoutHookResult mismatch"
            );
        }

        for c in rec["internalBodyRefusalCases"].as_array().unwrap() {
            let bot_id = c["botId"].as_str().unwrap();
            let thread_id = c["threadId"].as_str().unwrap();
            let got = crate::internal_cap::internal_body_refusal(&c["body"], bot_id, thread_id)
                .map(|err| json!({ "status": 403, "error": err }))
                .unwrap_or(Value::Null);
            assert_eq!(
                crate::js::stringify_raw(&got),
                crate::js::stringify_raw(&c["out"]),
                "internalBodyRefusal mismatch for {:?}",
                c["body"]
            );
        }

        let dir = std::env::temp_dir().join(format!("orb-spill-rec-{}", crate::js::new_id()));
        for c in rec["spillCases"].as_array().unwrap() {
            let key = c["key"].as_str().unwrap();
            let text = c["text"].as_str().unwrap();
            let max = c["max"].as_u64().unwrap() as usize;
            let full = spill_tool_result(&dir, key, text, max).unwrap();
            assert_eq!(full, c["full"].as_bool().unwrap());
            let file = dir.join(format!("{}.txt", sha256_hex(key)));
            assert_eq!(
                std::fs::read_to_string(&file).unwrap(),
                c["content"].as_str().unwrap()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);

        let dg = &rec["digestHookCases"];
        let full_digest = dg["fullDigest"].as_object().unwrap();
        assert_eq!(
            digest_prompt_line(full_digest, "Helper"),
            dg["fullPromptLine"].as_str().unwrap()
        );
        let late_expected = dg["lateCompleted"].as_object().unwrap();
        let mut preview_digest = full_digest.clone();
        preview_digest.insert("hookCoverage".into(), json!("preview"));
        let late_rows = vec![
            obj(
                json!({ "id": "m1", "kind": "activity", "turnId": "T1", "tool": { "name": "Bash", "summary": "echo hi", "itemId": "tu-1", "ok": true, "fullResult": true } }),
            ),
            obj(
                json!({ "id": "d1", "kind": "digest", "turnId": "T1", "digest": Value::Object(preview_digest) }),
            ),
        ];
        let (lid, ldig, ltxt) = digest_completed_late(&late_rows, "T1").unwrap();
        assert_eq!(lid, late_expected["id"].as_str().unwrap());
        assert_eq!(get_str(&ldig, "hookCoverage"), Some("full"));
        assert_eq!(ltxt, crate::digest::render_digest(&ldig));
    }

    /// What the original's `shellTimeoutHint` returns for each (`server/shell-timeout-hint.ts`, run on v0.1.177):
    /// its `\b` is ASCII, its `\s` is its own set, and under `m` a line also starts after `\r`, U+2028 and U+2029.
    #[test]
    fn shell_timeout_hint_reads_boundaries_spaces_and_line_starts_as_the_original_does() {
        let timed_out = "Command timed out after 5s";
        for (command, error, scan) in [
            ("find / -name x", "\u{e9}Command timed out after 5s", true),
            ("find / -name x", "Command timed out after\u{e9}", true),
            ("x\rfind / -name y", timed_out, true),
            ("x\u{2028}find /", timed_out, true),
            ("find\u{feff}/ x", timed_out, true),
            ("find\u{85}/ x", timed_out, false),
            ("(\u{feff}find /\u{feff}", timed_out, true),
            ("\u{e9}sudo find /", timed_out, true),
            ("asudo find /", timed_out, false),
            ("xfind /\u{85}", timed_out, false),
        ] {
            let hint = shell_timeout_hint(
                Some("Bash"),
                Some(&json!({ "command": command })),
                Some(error),
            )
            .unwrap_or_else(|| panic!("a hint for {error:?}"));
            assert_eq!(hint.contains("mdfind"), scan, "command: {command:?}");
        }
    }
}
