//! One-shot tool-less background text generation (`generateReview` in `server/drivers/claude.ts:1890-1971`,
//! `backgroundCallArgs` & `spawnBackgroundCall` in `server/drivers/claude-background.ts`).
//!
//! Strictly gated on [`ClaudeInstance::launch_is_ported`] (verification fixture CLI only):
//! real `claude` binaries are never launched from Rust.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

use crate::js::trim;
use crate::launch::{CliProbe, claude_cli_supports, claude_turn_environment, inherits_user_config};

use super::ClaudeInstance;
use super::pool::SessionPool;
use super::session::{CLI_KILL_GRACE, command_for_env, kill_cli_tree_async};
use super::temp::{create_private_temp_dir, remove_private_temp_dir};

/// `BACKGROUND_CALL_TIMEOUT_MS` (`server/drivers/claude-background.ts:8`).
pub const BACKGROUND_CALL_TIMEOUT_MS: u64 = 60_000;

/// `BACKGROUND_SETTINGS` (`server/drivers/claude-background.ts:12`).
pub const BACKGROUND_SETTINGS: &str = r#"{"alwaysThinkingEnabled":false,"disableAllHooks":true}"#;

/// Default model passed by `generateReview` (`server/drivers/claude.ts:1897`).
pub const BACKGROUND_DEFAULT_MODEL: &str = "claude-haiku-5-5";

/// Maximum stdout bytes accepted before killing the child (`server/drivers/claude.ts:1926`).
pub const BACKGROUND_MAX_STDOUT_BYTES: usize = 1_000_000;

/// RAII cleanup guard for the empty temporary working directory of a background call.
struct TempCwdGuard(PathBuf);

impl Drop for TempCwdGuard {
    fn drop(&mut self) {
        remove_private_temp_dir(&self.0);
    }
}

/// `backgroundCallArgs` (`server/drivers/claude-background.ts:15-30`, `server/drivers/claude.ts:1899`).
pub fn background_call_args(
    model: &str,
    output_format: &str,
    probe: &CliProbe,
    isolated: bool,
) -> Vec<String> {
    let mut args = vec![
        "-p".to_owned(),
        "--model".to_owned(),
        model.to_owned(),
        "--output-format".to_owned(),
        output_format.to_owned(),
        "--settings".to_owned(),
        BACKGROUND_SETTINGS.to_owned(),
    ];
    let supports = |flag: &str| probe.version.is_some() && claude_cli_supports(probe.version, flag);
    if supports("--tools") {
        args.push("--tools".to_owned());
        args.push(String::new());
    }
    if supports("--no-session-persistence") {
        args.push("--no-session-persistence".to_owned());
    }
    if isolated {
        if supports("--strict-mcp-config") {
            args.push("--strict-mcp-config".to_owned());
        }
        if supports("--setting-sources") {
            args.push("--setting-sources".to_owned());
            args.push("project".to_owned());
        }
    }
    args
}

/// Usage reported by Claude CLI `--output-format json` (`server/drivers/claude.ts:1941-1953`).
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundUsage {
    pub model: String,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cached_input: Option<u64>,
    pub cost_usd: Option<f64>,
}

/// Result of a one-shot background text call, preserving usage even when `is_error` is true.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BackgroundTextOutcome {
    pub text: Option<String>,
    pub usage: Option<BackgroundUsage>,
}

fn non_neg_u64(value: Option<&Value>) -> Option<u64> {
    let n = value?.as_f64()?;
    (n.is_finite() && n >= 0.0 && n <= u64::MAX as f64).then_some(n.trunc() as u64)
}

fn non_neg_f64(value: Option<&Value>) -> Option<f64> {
    let n = value?.as_f64()?;
    (n.is_finite() && n >= 0.0).then_some(n)
}

/// Parses `--output-format json` stdout and extracts both text and usage (`server/drivers/claude.ts:1938-1960`).
pub fn parse_background_json_with_usage(
    stdout: &str,
    default_model: &str,
) -> (Result<String, String>, Option<BackgroundUsage>) {
    let parsed: Value = match serde_json::from_str(stdout) {
        Ok(value) => value,
        Err(err) => return (Err(err.to_string()), None),
    };
    let Some(obj) = parsed.as_object() else {
        return (
            Err("Claude text generation returned no result".to_owned()),
            None,
        );
    };
    if obj.get("type").and_then(Value::as_str) != Some("result") {
        return (
            Err("Claude text generation returned no result".to_owned()),
            None,
        );
    }
    let usage_obj = obj.get("usage").and_then(Value::as_object);
    let cached_input = non_neg_u64(usage_obj.and_then(|u| u.get("cache_read_input_tokens")));
    let input_parts: Vec<u64> = [
        non_neg_u64(usage_obj.and_then(|u| u.get("input_tokens"))),
        cached_input,
        non_neg_u64(usage_obj.and_then(|u| u.get("cache_creation_input_tokens"))),
    ]
    .into_iter()
    .flatten()
    .collect();
    let input = (!input_parts.is_empty()).then(|| {
        input_parts
            .into_iter()
            .fold(0u64, |acc, v| acc.saturating_add(v))
    });
    let output = non_neg_u64(usage_obj.and_then(|u| u.get("output_tokens")));
    let cost_usd = non_neg_f64(obj.get("total_cost_usd"));
    let model = match obj.get("modelUsage").and_then(Value::as_object) {
        Some(models) if models.len() == 1 => models
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| default_model.to_owned()),
        Some(models) => models
            .keys()
            .find(|candidate| {
                candidate.as_str() == default_model
                    || candidate
                        .strip_prefix(default_model)
                        .is_some_and(|rest| rest.starts_with('-'))
            })
            .cloned()
            .unwrap_or_else(|| default_model.to_owned()),
        None => default_model.to_owned(),
    };
    let usage = Some(BackgroundUsage {
        model,
        input,
        output,
        cached_input,
        cost_usd,
    });
    if obj.get("is_error") == Some(&Value::Bool(true)) {
        let msg = obj
            .get("result")
            .and_then(Value::as_str)
            .map(trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Claude text generation failed");
        return (Err(msg.to_owned()), usage);
    }
    let Some(text) = obj.get("result").and_then(Value::as_str) else {
        return (
            Err("Claude text generation returned no text".to_owned()),
            usage,
        );
    };
    (Ok(trim(text).to_owned()), usage)
}

/// Parses `--output-format json` stdout from `generateReview` (`server/drivers/claude.ts:1938-1960`).
pub fn parse_background_json_result(stdout: &str) -> Result<String, String> {
    parse_background_json_with_usage(stdout, BACKGROUND_DEFAULT_MODEL).0
}

async fn read_bounded(
    mut reader: tokio::process::ChildStdout,
    limit: usize,
) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > limit {
                    return Err(());
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(_) => return Err(()),
        }
    }
}

async fn drain_stderr(mut reader: tokio::process::ChildStderr) {
    let mut buf = [0u8; 4096];
    while let Ok(n) = reader.read(&mut buf).await {
        if n == 0 {
            break;
        }
    }
}

impl SessionPool {
    /// One-shot background text generation (`ClaudeInstance` fixture CLI only).
    /// Returns `None` on non-fixture instances, spawn failure, timeout, cancellation, non-zero exit,
    /// oversized output (> 1 MB), or invalid JSON result — matching `askModel` (`server/memory-upkeep.ts:217-237`).
    pub async fn generate_text(
        &self,
        instance: &ClaudeInstance,
        prompt: &str,
        timeout_ms: u64,
        cancel: Option<Arc<Notify>>,
    ) -> Option<String> {
        self.generate_text_with_usage(instance, prompt, timeout_ms, cancel)
            .await
            .text
    }

    /// Variant of [`Self::generate_text`] that also returns extracted token/cost usage for ledger
    /// booking (`server/drivers/claude.ts:1937-1956`, `server/side-jobs.ts:145-157`).
    pub async fn generate_text_with_usage(
        &self,
        instance: &ClaudeInstance,
        prompt: &str,
        timeout_ms: u64,
        cancel: Option<Arc<Notify>>,
    ) -> BackgroundTextOutcome {
        // Hard safety gate: never spawn a real Claude CLI from Rust.
        if !instance.launch_is_ported() {
            return BackgroundTextOutcome::default();
        }
        let empty_instance_env = HashMap::new();
        let env = claude_turn_environment(&instance.env, &empty_instance_env);
        let probe = self.probe_cli(&instance.cli, &env).await;
        let isolated = !inherits_user_config(&env);
        let args = background_call_args(BACKGROUND_DEFAULT_MODEL, "json", &probe, isolated);
        let Ok(cwd) = create_private_temp_dir("omb-claude-background-") else {
            return BackgroundTextOutcome::default();
        };
        let _cwd_guard = TempCwdGuard(cwd.clone());

        let mut cmd = command_for_env(&instance.cli, &env);
        cmd.args(&args)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let Ok(mut child) = cmd.spawn() else {
            return BackgroundTextOutcome::default();
        };

        let (Some(mut stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return BackgroundTextOutcome::default();
        };

        let prompt_bytes = prompt.as_bytes().to_vec();
        let write_fut = async move {
            let _ = stdin.write_all(&prompt_bytes).await;
            let _ = stdin.shutdown().await;
            drop(stdin);
        };
        let stdout_task = tokio::spawn(read_bounded(stdout, BACKGROUND_MAX_STDOUT_BYTES));
        let stderr_task = tokio::spawn(drain_stderr(stderr));

        let timeout = Duration::from_millis(timeout_ms.max(1));
        let wait_result = async {
            write_fut.await;
            let status = child.wait().await.ok()?;
            let out = stdout_task.await.ok()?.ok()?;
            let _ = stderr_task.await;
            Some((status, out))
        };

        let outcome = match cancel {
            Some(notify) => {
                tokio::select! {
                    res = wait_result => res,
                    () = tokio::time::sleep(timeout) => {
                        let _ = kill_cli_tree_async(&mut child, CLI_KILL_GRACE).await;
                        None
                    }
                    () = notify.notified() => {
                        let _ = kill_cli_tree_async(&mut child, CLI_KILL_GRACE).await;
                        None
                    }
                }
            }
            None => {
                tokio::select! {
                    res = wait_result => res,
                    () = tokio::time::sleep(timeout) => {
                        let _ = kill_cli_tree_async(&mut child, CLI_KILL_GRACE).await;
                        None
                    }
                }
            }
        };

        let Some((status, bytes)) = outcome else {
            return BackgroundTextOutcome::default();
        };
        let Ok(raw) = String::from_utf8(bytes) else {
            return BackgroundTextOutcome::default();
        };
        let (parsed, usage) = parse_background_json_with_usage(&raw, BACKGROUND_DEFAULT_MODEL);
        let text = if status.success() { parsed.ok() } else { None };
        BackgroundTextOutcome { text, usage }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::IdlePolicy;

    #[test]
    fn background_args_match_original_for_modern_isolated_cli() {
        let probe = CliProbe {
            version: Some((2, 1, 303)),
            has_autocompact: Some(true),
        };
        let args = background_call_args("claude-haiku-5-5", "json", &probe, true);
        assert_eq!(
            args,
            vec![
                "-p",
                "--model",
                "claude-haiku-5-5",
                "--output-format",
                "json",
                "--settings",
                BACKGROUND_SETTINGS,
                "--tools",
                "",
                "--no-session-persistence",
                "--strict-mcp-config",
                "--setting-sources",
                "project",
            ]
        );
    }

    #[test]
    fn background_args_omit_version_gated_flags_when_version_unknown() {
        let probe = CliProbe {
            version: None,
            has_autocompact: None,
        };
        let args = background_call_args("claude-haiku-5-5", "text", &probe, true);
        assert_eq!(
            args,
            vec![
                "-p",
                "--model",
                "claude-haiku-5-5",
                "--output-format",
                "text",
                "--settings",
                BACKGROUND_SETTINGS,
            ]
        );
    }

    #[test]
    fn parses_json_result_envelope_and_rejects_errors() {
        let ok = r#"{"type":"result","is_error":false,"result":"  fake generated text\n"}"#;
        assert_eq!(
            parse_background_json_result(ok).unwrap(),
            "fake generated text"
        );
        let err = r#"{"type":"result","is_error":true,"result":"boom"}"#;
        assert_eq!(parse_background_json_result(err).unwrap_err(), "boom");
        let wrong_type = r#"{"type":"other","result":"x"}"#;
        assert!(parse_background_json_result(wrong_type).is_err());
    }

    #[tokio::test]
    async fn generate_text_refuses_non_fixture_cli() {
        let tmp = create_private_temp_dir("orb-bg-refuse-").unwrap();
        let pool = SessionPool::new(&tmp, IdlePolicy::from_env(&HashMap::new(), u64::MAX));
        let real_like = ClaudeInstance {
            instance_id: "claude".to_owned(),
            cli: PathBuf::from("/usr/local/bin/claude"),
            env: HashMap::new(),
        };
        assert!(!real_like.launch_is_ported());
        let out = pool.generate_text(&real_like, "hello", 1_000, None).await;
        assert!(out.is_none());
        remove_private_temp_dir(&tmp);
    }
}
