use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::js::Obj;
use crate::launch::CliProbe;

use super::broker::{
    DEFAULT_PERMISSION_TIMEOUT, PermissionBroker, broker_socket_candidates, permission_socket_path,
};
use super::frames::{CliFrame, parse_frame};
use super::temp::{
    create_private_temp_dir_in, create_private_temp_file_in, remove_private_temp_dir,
    temp_base_for, write_new_private_file,
};
use super::{Session, TurnLaunch};

/// Default `SIGTERM` -> `SIGKILL` grace window when terminating a CLI process tree.
pub const CLI_KILL_GRACE: Duration = Duration::from_millis(500);
/// Post-`SIGKILL` settle wait (`server/procs.ts:667` `wait(1_000)`).
const CLI_FORCE_KILL_WAIT: Duration = Duration::from_secs(1);
const CLI_KILL_POLL_STEP: Duration = Duration::from_millis(20);
/// Maximum bytes retained in a CLI child's stderr ring tail.
pub const STDERR_TAIL_MAX_BYTES: usize = 4096;
/// Maximum UTF-16 code units of trimmed stderr appended to early-exit errors (`claude.ts:1723`).
const EARLY_EXIT_STDERR_CHARS: usize = 300;

/// Bounded UTF-8 tail buffer for a CLI child's stderr pipe.
#[derive(Debug, Default)]
pub(super) struct StderrTail {
    bytes: Vec<u8>,
}

impl StderrTail {
    pub(super) fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if chunk.len() >= STDERR_TAIL_MAX_BYTES {
            self.bytes.clear();
            self.bytes
                .extend_from_slice(&chunk[chunk.len() - STDERR_TAIL_MAX_BYTES..]);
            return;
        }
        let overflow = self
            .bytes
            .len()
            .saturating_add(chunk.len())
            .saturating_sub(STDERR_TAIL_MAX_BYTES);
        if overflow > 0 {
            self.bytes.drain(..overflow);
        }
        self.bytes.extend_from_slice(chunk);
    }

    pub(super) fn snapshot(&self) -> String {
        // Front-truncation can land inside a multi-byte UTF-8 sequence; skip leading continuation
        // bytes (`0b10xxxxxx`) so valid UTF-8 characters after the cut decode cleanly.
        let start = self
            .bytes
            .iter()
            .take(3)
            .take_while(|&&b| (b & 0b1100_0000) == 0b1000_0000)
            .count();
        String::from_utf8_lossy(&self.bytes[start..]).into_owned()
    }
}

#[cfg(unix)]
fn valid_group_pid(raw: u32) -> Option<rustix::process::Pid> {
    if raw <= 1 || raw == std::process::id() {
        return None;
    }
    i32::try_from(raw)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
}

#[cfg(unix)]
fn signal_cli_tree(pid: Option<u32>, signal: rustix::process::Signal, child_exited: bool) {
    use rustix::process::{kill_process, kill_process_group};
    let Some(pid) = pid.and_then(valid_group_pid) else {
        return;
    };
    if kill_process_group(pid, signal).is_err() && !child_exited {
        let _ = kill_process(pid, signal);
    }
}

#[cfg(unix)]
fn cli_group_gone(pid: Option<u32>) -> bool {
    use rustix::io::Errno;
    use rustix::process::test_kill_process_group;
    let Some(pid) = pid.and_then(valid_group_pid) else {
        return true;
    };
    matches!(test_kill_process_group(pid), Err(Errno::SRCH))
}

#[cfg(unix)]
async fn wait_tree_gone_async(
    child: &mut tokio::process::Child,
    status: &mut Option<ExitStatus>,
    pid: Option<u32>,
    timeout: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if status.is_none()
            && let Ok(Some(found)) = child.try_wait()
        {
            *status = Some(found);
        }
        if status.is_some() && cli_group_gone(pid) {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let step = (deadline - now).min(CLI_KILL_POLL_STEP);
        if status.is_none() {
            if let Ok(Ok(found)) = tokio::time::timeout(step, child.wait()).await {
                *status = Some(found);
            }
        } else {
            tokio::time::sleep(step).await;
        }
    }
}

#[cfg(unix)]
fn wait_tree_gone_sync(
    child: &mut tokio::process::Child,
    status: &mut Option<ExitStatus>,
    pid: Option<u32>,
    timeout: Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if status.is_none()
            && let Ok(Some(found)) = child.try_wait()
        {
            *status = Some(found);
        }
        if status.is_some() && cli_group_gone(pid) {
            return true;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep((deadline - now).min(CLI_KILL_POLL_STEP));
    }
}

/// Asynchronously stops `child` and its entire Unix process group (`killCliTree`,
/// `server/procs.ts:605-668`): sends `SIGTERM` to the process group (falling back to the child
/// PID), waits up to `grace` for exit & group disappearance, then escalates to `SIGKILL` on the
/// process group + `child.kill().await`.
pub async fn kill_cli_tree_async(child: &mut tokio::process::Child, grace: Duration) -> bool {
    let pgid = child.id();
    kill_cli_tree_with_pgid_async(child, pgid, grace).await.0
}

pub(super) async fn kill_cli_tree_with_pgid_async(
    child: &mut tokio::process::Child,
    pgid: Option<u32>,
    grace: Duration,
) -> (bool, Option<ExitStatus>) {
    let pid = pgid.or_else(|| child.id());
    let mut status = child.try_wait().ok().flatten();

    #[cfg(unix)]
    {
        if status.is_some() && cli_group_gone(pid) {
            return (true, status);
        }
        signal_cli_tree(pid, rustix::process::Signal::TERM, status.is_some());
        if wait_tree_gone_async(child, &mut status, pid, grace).await {
            return (true, status);
        }
        signal_cli_tree(pid, rustix::process::Signal::KILL, status.is_some());
        if status.is_none() {
            let _ = child.kill().await;
            if let Ok(Some(found)) = child.try_wait() {
                status = Some(found);
            }
        }
        let gone = wait_tree_gone_async(child, &mut status, pid, CLI_FORCE_KILL_WAIT).await;
        (gone, status)
    }

    #[cfg(not(unix))]
    {
        let _ = (pid, grace);
        if status.is_none() {
            let _ = child.kill().await;
            status = child.try_wait().ok().flatten();
        }
        (true, status)
    }
}

/// Synchronously stops `child` and its entire Unix process group (`SIGTERM`, wait up to `grace`,
/// then `SIGKILL` on the process group + `child.start_kill()`).
pub fn kill_cli_tree_sync(child: &mut tokio::process::Child, grace: Duration) -> bool {
    let pgid = child.id();
    kill_cli_tree_with_pgid_sync(child, pgid, grace)
}

pub(super) fn kill_cli_tree_with_pgid_sync(
    child: &mut tokio::process::Child,
    pgid: Option<u32>,
    grace: Duration,
) -> bool {
    let pid = pgid.or_else(|| child.id());
    let mut status = child.try_wait().ok().flatten();

    #[cfg(unix)]
    {
        if status.is_some() && cli_group_gone(pid) {
            return true;
        }
        signal_cli_tree(pid, rustix::process::Signal::TERM, status.is_some());
        if wait_tree_gone_sync(child, &mut status, pid, grace) {
            return true;
        }
        signal_cli_tree(pid, rustix::process::Signal::KILL, status.is_some());
        if status.is_none() {
            let _ = child.start_kill();
        }
        wait_tree_gone_sync(child, &mut status, pid, CLI_FORCE_KILL_WAIT)
    }

    #[cfg(not(unix))]
    {
        let _ = (pid, grace);
        if status.is_none() {
            let _ = child.start_kill();
        }
        true
    }
}

#[cfg(unix)]
fn signal_name(sig: i32) -> String {
    use rustix::process::Signal;
    let known: &[(Signal, &str)] = &[
        (Signal::HUP, "SIGHUP"),
        (Signal::INT, "SIGINT"),
        (Signal::QUIT, "SIGQUIT"),
        (Signal::ILL, "SIGILL"),
        (Signal::TRAP, "SIGTRAP"),
        (Signal::ABORT, "SIGABRT"),
        (Signal::BUS, "SIGBUS"),
        (Signal::FPE, "SIGFPE"),
        (Signal::KILL, "SIGKILL"),
        (Signal::USR1, "SIGUSR1"),
        (Signal::SEGV, "SIGSEGV"),
        (Signal::USR2, "SIGUSR2"),
        (Signal::PIPE, "SIGPIPE"),
        (Signal::ALARM, "SIGALRM"),
        (Signal::TERM, "SIGTERM"),
        (Signal::XCPU, "SIGXCPU"),
        (Signal::XFSZ, "SIGXFSZ"),
        (Signal::SYS, "SIGSYS"),
    ];
    for &(signal, name) in known {
        if signal.as_raw() == sig {
            return name.to_owned();
        }
    }
    format!("SIG{sig}")
}

fn suffix_utf16(text: &str, max_units: usize) -> &str {
    let total = crate::js::utf16_len(text);
    if total <= max_units {
        return text;
    }
    let skip = total - max_units;
    let mut seen = 0usize;
    for (idx, ch) in text.char_indices() {
        if seen >= skip {
            return &text[idx..];
        }
        seen += ch.len_utf16();
    }
    ""
}

/// Formats an early CLI exit before `result` in the exact `host_fault::engine_exit` shape:
/// `claude exited <code> before result[: <tail>]` or
/// `claude exited null (signal <sig>) before result[: <tail>]`.
pub(super) fn format_early_exit_error(status: Option<ExitStatus>, stderr: &str) -> String {
    let head = match status {
        Some(status) => match status.code() {
            Some(code) => format!("claude exited {code} before result"),
            None => {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    match status.signal() {
                        Some(sig) => format!(
                            "claude exited null (signal {}) before result",
                            signal_name(sig)
                        ),
                        None => "claude exited null before result".to_owned(),
                    }
                }
                #[cfg(not(unix))]
                {
                    "claude exited null before result".to_owned()
                }
            }
        },
        None => "claude exited null before result".to_owned(),
    };
    let trimmed = crate::js::trim(stderr);
    if trimmed.is_empty() {
        head
    } else {
        format!("{head}: {}", suffix_utf16(trimmed, EARLY_EXIT_STDERR_CHARS))
    }
}

/// A script is run by Node, as the Agent SDK runs one; anything else is the native CLI itself.
pub(super) fn command_for_env(
    cli: &Path,
    env: &HashMap<String, String>,
) -> tokio::process::Command {
    let script = cli
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext, "js" | "mjs" | "cjs" | "ts" | "mts"));
    let mut command = if script {
        // Found on the CLI's own PATH, as the Agent SDK finds it.
        let mut command = tokio::process::Command::new("node");
        command.arg(cli);
        command
    } else {
        tokio::process::Command::new(cli)
    };
    command.env_clear().envs(env);
    command
}

/// Runs `cli --version` and (when version is readable) `cli --help` with an 8 s timeout each
/// (`server/cli-version-probe.ts`, `server/drivers/claude.ts:793-814`).
pub(super) async fn probe_cli_uncached(cli: &Path, env: &HashMap<String, String>) -> CliProbe {
    let run_flag = |flag: &str| {
        let mut cmd = command_for_env(cli, env);
        cmd.arg(flag)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        async move {
            let child = cmd.spawn().ok()?;
            let out = tokio::time::timeout(Duration::from_secs(8), child.wait_with_output())
                .await
                .ok()?
                .ok()?;
            if !out.status.success() {
                return None;
            }
            String::from_utf8(out.stdout).ok()
        }
    };
    let version = run_flag("--version")
        .await
        .and_then(|out| crate::launch::parse_claude_cli_version(Some(&out)));
    let has_autocompact = if version.is_some() {
        run_flag("--help")
            .await
            .map(|help| crate::launch::help_lists_autocompact(&help))
    } else {
        None
    };
    CliProbe {
        version,
        has_autocompact,
    }
}

/// Maps OpenMausBot's effective approval mode to Claude CLI `--permission-mode`
/// (`server/drivers/claude.ts:1006-1010`).
pub fn claude_permission_mode(approval_mode: &str) -> &'static str {
    match approval_mode {
        "full" => "bypassPermissions",
        "auto" => "auto",
        "edits" => "acceptEdits",
        _ => "default",
    }
}

/// `withLoopbackNoProxy` (`server/drivers/own-mcp-http.ts:26-29`): ensures an engine using an
/// outbound HTTP proxy still reaches this server's loopback MCP HTTP endpoints directly.
fn with_loopback_no_proxy(env: &mut HashMap<String, String>) {
    const LOOPBACK: [&str; 3] = ["127.0.0.1", "localhost", "::1"];
    let mut hosts: Vec<String> = Vec::new();
    for key in ["NO_PROXY", "no_proxy"] {
        if let Some(raw) = env.get(key) {
            for host in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if !hosts.iter().any(|existing| existing == host) {
                    hosts.push(host.to_owned());
                }
            }
        }
    }
    for host in LOOPBACK {
        if !hosts.iter().any(|existing| existing == host) {
            hosts.push(host.to_owned());
        }
    }
    let joined = hosts.join(",");
    env.insert("NO_PROXY".to_owned(), joined.clone());
    env.insert("no_proxy".to_owned(), joined);
}

pub(super) struct PreparedLaunch {
    pub(super) turn_env: HashMap<String, String>,
    permission_mode: &'static str,
    permission_prompt_tool: bool,
    isolated: bool,
    compact_window: Option<String>,
    passed_autocompact: bool,
    tool_search: String,
    settings_json: Option<String>,
    mcp_servers: Obj,
    allowed_tools: Vec<String>,
    expected_socket_path: Option<PathBuf>,
    contract: String,
}

impl TurnLaunch {
    /// Computes the B2 launch inputs and warm-session contract key
    /// (`argsKey`, `server/drivers/claude.ts:1195-1211`).
    pub(super) fn prepare(&self, probe: &CliProbe, data_dir: &Path) -> PreparedLaunch {
        let empty_instance_env = HashMap::new();
        let mut turn_env =
            crate::launch::claude_turn_environment(&self.instance.env, &empty_instance_env);
        // Inject OMB_HOOK_URL and OMB_HOOK_TOKEN_FILE BEFORE `botSettingsFor` so bot-own
        // `.claude/settings.json` `env` entries cannot override them (`server/drivers/claude.ts:1168-1180`).
        let hook_settings = if let Some(hooks) = &self.hooks {
            turn_env.insert("OMB_HOOK_URL".to_owned(), hooks.url.clone());
            turn_env.insert(
                "OMB_HOOK_TOKEN_FILE".to_owned(),
                hooks.token_file.to_string_lossy().into_owned(),
            );
            Some(crate::hooks::claude_hook_settings(
                &hooks.helper_exe,
                &hooks.helper_subcommand,
                cfg!(windows),
            ))
        } else {
            None
        };
        let mut mcp_servers = Obj::new();
        let mut allowed_tools = Vec::new();
        let mut expected_socket_path = None;
        if let Some(perm) = &self.permission {
            let socket_path = permission_socket_path(data_dir, &perm.thread_id, Some(&perm.bot_id));
            mcp_servers.insert(
                "ogb".to_owned(),
                json!({
                    "command": perm.proxy_exe.to_string_lossy().into_owned(),
                    "args": [
                        perm.proxy_subcommand.clone(),
                        socket_path.to_string_lossy().into_owned(),
                    ],
                    "env": {},
                    "alwaysLoad": true,
                }),
            );
            allowed_tools.push("mcp__ogb".to_owned());
            expected_socket_path = Some(socket_path);
        }
        let permission_mode = claude_permission_mode(&self.approval_mode);
        let permission_prompt_tool =
            permission_mode != "bypassPermissions" && self.permission.is_some();
        for mount in &self.mcp_http_servers {
            mcp_servers.insert(
                mount.name.clone(),
                json!({
                    "type": "http",
                    "url": mount.url,
                    "headers": {
                        "Authorization": format!("Bearer {}", mount.token),
                    },
                }),
            );
            allowed_tools.push(format!("mcp__{}", mount.name));
        }
        if !self.mcp_http_servers.is_empty() {
            with_loopback_no_proxy(&mut turn_env);
        }
        let isolated = !crate::launch::inherits_user_config(&turn_env);
        let compact_window = crate::launch::auto_compact_window(&turn_env, Some(&self.model));
        let passed_autocompact = compact_window.is_some() && probe.has_autocompact == Some(true);
        let (tool_search, settings) = crate::launch::build_settings(
            &self.cwd,
            &turn_env,
            &empty_instance_env,
            self.bot_settings_file.as_deref(),
            isolated,
            hook_settings.as_ref(),
        );
        let settings_json =
            (!settings.is_empty()).then(|| crate::js::stringify(&Value::Object(settings)));
        let mcp_servers_json = crate::js::stringify(&Value::Object(mcp_servers.clone()));
        let keyed =
            crate::prompt::keyed_stable(Some(&self.system_stable), Some(&self.system_roster))
                .unwrap_or_default();
        // Matches `argsKey`: `permission_mode`, `permission_prompt_tool`, `mcpServers`,
        // `allowedTools`, and merged settings JSON are part of the contract, while the hook token
        // file's raw bearer is NEVER included here.
        let contract = format!(
            "{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}",
            self.instance.cli.display(),
            self.model,
            self.cwd.display(),
            permission_mode,
            permission_prompt_tool,
            keyed,
            isolated,
            passed_autocompact,
            compact_window.as_deref().unwrap_or(""),
            tool_search,
            settings_json.as_deref().unwrap_or(""),
            self.hooks.is_some(),
            mcp_servers_json,
            allowed_tools.join(","),
        );
        PreparedLaunch {
            turn_env,
            permission_mode,
            permission_prompt_tool,
            isolated,
            compact_window,
            passed_autocompact,
            tool_search,
            settings_json,
            mcp_servers,
            allowed_tools,
            expected_socket_path,
            contract,
        }
    }

    #[cfg(test)]
    fn contract(&self) -> String {
        self.prepare(&CliProbe::default(), Path::new("/tmp/omb-contract-test"))
            .contract
    }
}

/// A thread's CLI process, between and during its turns.
pub struct LiveSession {
    pub(super) child: tokio::process::Child,
    /// POSIX process-group leader PID captured at spawn (`command.process_group(0)`), retained so
    /// surviving grandchildren can still be reaped even if the root child exited first.
    pgid: Option<u32>,
    pub(super) stdin: Option<tokio::process::ChildStdin>,
    /// The process's stdout, as frames; closes immediately when CLI stdout reaches EOF.
    pub(super) stdout_frames: mpsc::UnboundedReceiver<CliFrame>,
    /// Shared bounded tail buffer of the child's stderr pipe.
    stderr_tail: Arc<Mutex<StderrTail>>,
    /// Background task draining `child.stderr` into `stderr_tail`.
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    /// Frames emitted by the thread's permission/question socket broker (`ogb`).
    pub(super) broker_frames: mpsc::UnboundedReceiver<CliFrame>,
    /// Live Unix domain socket broker for this CLI process (`perm-<tag>.sock`).
    pub(super) broker: Option<Arc<PermissionBroker>>,
    contract: String,
    /// The session the process reported (`system/init`).
    pub(super) session_id: Option<String>,
    /// The session's running cost before the next turn (`costTotal`): not worked out yet, unknown,
    /// or the total.
    cost_total: Option<Option<f64>>,
    /// The `system_roster` baked into this process's `--append-system-prompt-file` at launch
    /// (`session.roster.launched`, restored on `compact_boundary`).
    pub(super) roster_launched: String,
    /// The last `system_roster` this process received (at launch or via `withRosterNote`).
    pub(super) roster_now: String,
    /// The last `system_volatile` this process received (at launch or via `withVolatileNote`).
    /// `None` mirrors the original's spare-process prestart state (`volatile: null`).
    pub(super) volatile: Option<String>,
    /// Private temp dir (`0o700`) holding `--append-system-prompt-file` (`prompt.txt`, `0o600`),
    /// removed as soon as this process's first turn settles (`server/drivers/claude.ts:1404-1406`),
    /// or earlier on launch failure (`:1261`), mid-turn crash (`:907`), or close (`:1820`).
    prompt_dir: Option<PathBuf>,
    /// Private temp dir (`0o700`, `omb-mcp-*`) holding `--mcp-config` (`mcp.json`, `0o600`) and
    /// `--settings` (`auth-settings.json`, `0o600`), removed at the exact same 4 sites as
    /// `prompt_dir` (`server/drivers/claude.ts:1158-1191, 1254-1259, 1404, 1820`).
    mcp_dir: Option<PathBuf>,
}

impl LiveSession {
    pub(super) fn clear_temp_dirs(&mut self) {
        if let Some(dir) = self.prompt_dir.as_deref()
            && remove_private_temp_dir(dir)
        {
            self.prompt_dir = None;
        }
        if let Some(dir) = self.mcp_dir.as_deref()
            && remove_private_temp_dir(dir)
        {
            self.mcp_dir = None;
        }
    }

    pub(super) fn pause_broker(&self) {
        if let Some(broker) = &self.broker {
            broker.pause();
        }
    }

    pub(super) fn close_broker(&self) {
        if let Some(broker) = &self.broker {
            broker.close();
        }
    }

    pub(super) fn tracked_temp_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(dir) = &self.prompt_dir {
            dirs.push(dir.clone());
        }
        if let Some(dir) = &self.mcp_dir {
            dirs.push(dir.clone());
        }
        dirs
    }

    pub(super) async fn start(
        launch: &TurnLaunch,
        probe: &CliProbe,
        prepared: &PreparedLaunch,
        data_dir: &Path,
    ) -> Result<Self, String> {
        Self::start_with_prefixes(launch, probe, prepared, data_dir, "omb-system-", "omb-mcp-")
            .await
    }

    pub(super) async fn start_with_prefixes(
        launch: &TurnLaunch,
        probe: &CliProbe,
        prepared: &PreparedLaunch,
        data_dir: &Path,
        prompt_prefix: &str,
        mcp_prefix: &str,
    ) -> Result<Self, String> {
        // `ensureTaskWorkspace` (`server/workspace.ts:26`): owner-only `0o700` directly.
        let mut cwd_builder = std::fs::DirBuilder::new();
        cwd_builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            cwd_builder.mode(0o700);
        }
        cwd_builder
            .create(&launch.cwd)
            .map_err(|e| format!("the thread's folder could not be made: {e}"))?;

        let temp_base = temp_base_for(&prepared.turn_env);
        let _ = &prepared.tool_search;

        // `server/drivers/claude.ts:1158-1191`: ONE private `0o700` `omb-mcp-*` directory holds
        // both `mcp.json` (`--mcp-config`) and `auth-settings.json` (`--settings`).
        let needs_mcp_dir = !prepared.mcp_servers.is_empty() || prepared.settings_json.is_some();
        let mcp_dir = if needs_mcp_dir {
            Some(create_private_temp_dir_in(&temp_base, mcp_prefix)?)
        } else {
            None
        };

        // `server/drivers/claude.ts:1268-1272`: `mkdtempSync(tmpdir + "/omb-system-")` (0700) +
        // `writeFileSync(..., { mode: 0o600 })`.
        let (prompt_dir, prompt_file) = if !launch.system_stable.is_empty() {
            match create_private_temp_file_in(
                &temp_base,
                prompt_prefix,
                "prompt.txt",
                &launch.system_stable,
            ) {
                Ok((dir, file)) => (Some(dir), Some(file)),
                Err(err) => {
                    if let Some(dir) = &mcp_dir {
                        let _ = remove_private_temp_dir(dir);
                    }
                    return Err(err);
                }
            }
        } else {
            (None, None)
        };

        let cleanup_unowned = |broker: &Option<Arc<PermissionBroker>>| {
            if let Some(b) = broker {
                b.close();
            }
            if let Some(dir) = &prompt_dir {
                let _ = remove_private_temp_dir(dir);
            }
            if let Some(dir) = &mcp_dir {
                let _ = remove_private_temp_dir(dir);
            }
        };

        let (broker_tx, broker_frames) = mpsc::unbounded_channel();
        let mut mcp_servers = prepared.mcp_servers.clone();
        let broker = if let Some(perm) = &launch.permission {
            let candidates =
                broker_socket_candidates(data_dir, &temp_base, &perm.thread_id, Some(&perm.bot_id));
            match PermissionBroker::start(&candidates, broker_tx, DEFAULT_PERMISSION_TIMEOUT).await
            {
                Ok(broker) => {
                    if prepared.expected_socket_path.as_deref() != Some(broker.socket_path()) {
                        mcp_servers.insert(
                            "ogb".to_owned(),
                            json!({
                                "command": perm.proxy_exe.to_string_lossy().into_owned(),
                                "args": [
                                    perm.proxy_subcommand.clone(),
                                    broker.socket_path().to_string_lossy().into_owned(),
                                ],
                                "env": {},
                                "alwaysLoad": true,
                            }),
                        );
                    }
                    Some(broker)
                }
                Err(err) => {
                    cleanup_unowned(&None);
                    return Err(err);
                }
            }
        } else {
            None
        };

        // Write `mcp.json` and `auth-settings.json` AFTER the broker selects its real socket path
        // (`server/drivers/claude.ts:1326-1332`).
        let mcp_file = if !mcp_servers.is_empty()
            && let Some(dir) = &mcp_dir
        {
            let file = dir.join("mcp.json");
            let contents = crate::js::stringify(&json!({ "mcpServers": mcp_servers }));
            if let Err(err) = write_new_private_file(&file, &contents) {
                cleanup_unowned(&broker);
                return Err(err);
            }
            Some(file)
        } else {
            None
        };

        let settings_file = if let Some(json) = &prepared.settings_json
            && let Some(dir) = &mcp_dir
        {
            let file = dir.join("auth-settings.json");
            if let Err(err) = write_new_private_file(&file, json) {
                cleanup_unowned(&broker);
                return Err(err);
            }
            Some(file)
        } else {
            None
        };

        let mut command = command_for_env(&launch.instance.cli, &prepared.turn_env);
        command
            .args([
                "-p",
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
            ])
            .args(["--permission-mode", prepared.permission_mode]);
        if crate::launch::replays_user_messages(probe.version) {
            command.arg("--replay-user-messages");
        }
        let disallowed = crate::launch::unusable_built_ins(prepared.isolated, false, false);
        if !disallowed.is_empty() {
            command.args(["--disallowedTools", &disallowed.join(",")]);
        }
        if prepared.isolated {
            if crate::launch::claude_cli_supports(probe.version, "--strict-mcp-config") {
                command.arg("--strict-mcp-config");
            }
            if crate::launch::claude_cli_supports(probe.version, "--setting-sources") {
                command.args(["--setting-sources", "project"]);
            }
        }
        if prepared.passed_autocompact
            && let Some(window) = &prepared.compact_window
        {
            command.args(["--autocompact", window]);
        }
        if probe.version.is_some()
            && crate::launch::claude_cli_supports(probe.version, "--system-prompt-snapshot")
        {
            command.args(["--system-prompt-snapshot", "off"]);
        }
        command.args(["--model", &launch.model]);
        if prepared.permission_prompt_tool {
            command.args(["--permission-prompt-tool", "mcp__ogb__approve"]);
        }
        if let Some(file) = &mcp_file {
            command.arg("--mcp-config").arg(file);
            command.args(["--allowedTools", &prepared.allowed_tools.join(",")]);
        }
        if let Some(file) = &settings_file {
            command.arg("--settings").arg(file);
        }
        if let Some(file) = &prompt_file {
            command.arg("--append-system-prompt-file").arg(file);
        }
        match &launch.session {
            Session::New(id) => command.args(["--session-id", id]),
            Session::Resume(id) => command.args(["--resume", id]),
        };
        command
            .current_dir(&launch.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let spawned = command.spawn().map_err(|e| {
            format!(
                "the Claude CLI could not be started ({}): {e}",
                launch.instance.cli.display()
            )
        });
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                // Site 2: launch/start failure (`server/drivers/claude.ts:1251-1265`).
                cleanup_unowned(&broker);
                return Err(error);
            }
        };
        let pgid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (frames_tx, stdout_frames) = mpsc::unbounded_channel();
        if let Some(stdout) = stdout {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(frame) = parse_frame(&line)
                        && frames_tx.send(frame).is_err()
                    {
                        break;
                    }
                }
            });
        }
        let stderr_tail = Arc::new(Mutex::new(StderrTail::default()));
        let stderr_task = stderr.map(|mut reader| {
            let tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                while let Ok(n) = reader.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    tail.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(&buf[..n]);
                }
            })
        });
        Ok(Self {
            child,
            pgid,
            stdin,
            stdout_frames,
            stderr_tail,
            stderr_task,
            broker_frames,
            broker,
            contract: prepared.contract.clone(),
            session_id: None,
            cost_total: None,
            roster_launched: launch.system_roster.clone(),
            roster_now: launch.system_roster.clone(),
            volatile: Some(launch.system_volatile.clone()),
            prompt_dir,
            mcp_dir,
        })
    }

    /// Whether this process can take `launch`'s turn: still running, started with the same things,
    /// and holding the session the thread continues in.
    pub(super) fn serves(&mut self, launch: &TurnLaunch, prepared: &PreparedLaunch) -> bool {
        let same_session = match &launch.session {
            Session::Resume(id) => self.session_id.as_deref() == Some(id.as_str()),
            Session::New(_) => false,
        };
        same_session
            && self.contract == prepared.contract
            && self.stdin.is_some()
            && matches!(self.child.try_wait(), Ok(None))
    }

    pub(super) async fn say(&mut self, prompt: &str) -> Result<(), String> {
        let stdin = self.stdin.as_mut().ok_or("the Claude CLI has no stdin")?;
        let line = crate::js::stringify(
            &json!({ "type": "user", "message": { "role": "user", "content": prompt } }),
        );
        stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .map_err(|e| format!("the Claude CLI did not take the message: {e}"))?;
        stdin.flush().await.map_err(|e| e.to_string())
    }

    /// Writes a live mid-turn steering message with its unique `uuid` (`steer` / `writeUser` in
    /// `server/drivers/claude.ts:1849-1868`).
    pub(super) async fn say_with_uuid(&mut self, prompt: &str, uuid: &str) -> Result<(), String> {
        let stdin = self.stdin.as_mut().ok_or("the Claude CLI has no stdin")?;
        let line = crate::js::stringify(&json!({
            "type": "user",
            "message": { "role": "user", "content": prompt },
            "uuid": uuid,
        }));
        stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .map_err(|e| format!("the Claude CLI did not take the steered message: {e}"))?;
        stdin.flush().await.map_err(|e| e.to_string())
    }

    /// A `result`'s running total turned into the turn's cost (`noteCostState`, then the turn's
    /// `settle`). `usage`: the turn's own tokens, which tell which state a resumed session restored.
    pub(super) fn turn_cost(
        &mut self,
        data_dir: &Path,
        total: Option<f64>,
        model_usage: Option<&Value>,
        usage: Option<&Value>,
    ) -> Option<f64> {
        let reported = total.map(|total| json!(total));
        if let Some(state) = crate::cost::snapshot(reported.as_ref(), model_usage) {
            if self.cost_total.is_none() {
                let tokens = |key: &str| {
                    usage
                        .and_then(|usage| usage.get(key))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                };
                let turn = [
                    tokens("input_tokens"),
                    tokens("cache_read_input_tokens"),
                    tokens("cache_creation_input_tokens"),
                    tokens("output_tokens"),
                ];
                self.cost_total = Some(self.session_id.as_deref().map(|session| {
                    crate::cost::restored_base(
                        &crate::cost::history_of(data_dir, session),
                        &state,
                        turn,
                    )
                }));
            }
            if let Some(session) = &self.session_id {
                crate::cost::record(data_dir, session, &state);
            }
        }
        let cost = crate::cost::turn_cost(total, self.cost_total.flatten());
        if total.is_some() {
            self.cost_total = Some(total);
        }
        cost
    }

    pub(super) fn stderr_tail_snapshot(&self) -> String {
        self.stderr_tail
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot()
    }

    /// Synchronously kills the CLI and its entire process group (`SessionPool::close_all`).
    pub(super) fn kill_tree_sync(&mut self, grace: Duration) {
        let pgid = self.pgid.take();
        let _ = kill_cli_tree_with_pgid_sync(&mut self.child, pgid, grace);
    }

    /// Finalizes a CLI that closed stdout before emitting `result`: waits briefly for its exit
    /// status, reaps any surviving descendant processes in its group (`killCliTree(child, 0)`),
    /// drains its bounded stderr tail, cleans up private temp dirs, and formats the exit cause.
    pub(super) async fn finish_early_exit(mut self) -> String {
        drop(self.stdin.take());
        let mut status =
            match tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await {
                Ok(Ok(status)) => Some(status),
                _ => self.child.try_wait().ok().flatten(),
            };
        let pgid = self.pgid.take();
        let grace = if status.is_some() {
            Duration::ZERO
        } else {
            CLI_KILL_GRACE
        };
        let (_, reaped) = kill_cli_tree_with_pgid_async(&mut self.child, pgid, grace).await;
        if status.is_none() {
            status = reaped;
        }
        if let Some(task) = self.stderr_task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(200), task).await;
        }
        let stderr = self.stderr_tail_snapshot();
        self.clear_temp_dirs();
        format_early_exit_error(status, &stderr)
    }

    /// `stopSession`: ends the CLI and its entire process tree (`killCliTree`) before returning,
    /// so the turn's end is told only after the process tree is gone.
    pub(super) async fn stop(mut self) {
        self.close_broker();
        drop(self.stdin.take());
        let pgid = self.pgid.take();
        let _ = kill_cli_tree_with_pgid_async(&mut self.child, pgid, CLI_KILL_GRACE).await;
        // Site 3/4: stopped turn / process close (`server/drivers/claude.ts:1405, 1820`).
        self.clear_temp_dirs();
    }

    /// `closeSession`: stdin is closed so the CLI ends by itself; after 5 s (or if any descendant
    /// remains in its process group after exit), `kill_cli_tree_async` reaps the whole tree.
    pub(super) fn close(mut self) {
        self.close_broker();
        // Site 4: close/replace (`server/drivers/claude.ts:1820`): remove private temp dirs now
        // rather than waiting up to 5 s for the background wait task to drop `self`.
        self.clear_temp_dirs();
        drop(self.stdin.take());
        tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await;
            let pgid = self.pgid.take();
            let _ = kill_cli_tree_with_pgid_async(&mut self.child, pgid, CLI_KILL_GRACE).await;
        });
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.close_broker();
        self.clear_temp_dirs();
        if let Some(pgid) = self.pgid.take() {
            #[cfg(unix)]
            {
                let exited = matches!(self.child.try_wait(), Ok(Some(_)));
                if !exited || !cli_group_gone(Some(pgid)) {
                    signal_cli_tree(Some(pgid), rustix::process::Signal::KILL, exited);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::ClaudeInstance;

    #[test]
    fn contract_uses_keyed_stable_ignoring_roster_and_volatile_and_diverging_on_just_do_it() {
        let base_launch = |stable: &str, roster: &str, volatile: &str| TurnLaunch {
            instance: ClaudeInstance {
                instance_id: "claude".to_owned(),
                cli: PathBuf::from("/fake/fake-claude-cli.ts"),
                env: HashMap::new(),
            },
            session: Session::Resume("S-1".to_owned()),
            model: "claude-sonnet-5".to_owned(),
            cwd: PathBuf::from("/tmp/work"),
            approval_mode: "full".to_owned(),
            bot_settings_file: None,
            hooks: None,
            permission: None,
            mcp_http_servers: Vec::new(),
            prompt: "hi".to_owned(),
            system_stable: stable.to_owned(),
            system_roster: roster.to_owned(),
            system_volatile: volatile.to_owned(),
            mention_turn: false,
        };
        let r1 = "\n[TEAM ROSTER]\n- Alpha\n[/TEAM ROSTER]";
        let r2 = "\n[TEAM ROSTER]\n- Alpha\n- Beta\n[/TEAM ROSTER]";
        let just_do_it = crate::prompt::just_do_it_prompt("full", false);
        let a = base_launch(
            &format!("You are A.\n\n{just_do_it}{r1}\n\nHow you talk"),
            r1,
            "vol-1",
        );
        let b = base_launch(
            &format!("You are A.\n\n{just_do_it}{r2}\n\nHow you talk"),
            r2,
            "vol-2",
        );
        // Changing roster or volatile alone keeps the exact same contract key.
        assert_eq!(a.contract(), b.contract());
        // Changing stable wrapper content (e.g., SOUL.md) changes the contract key.
        let c = base_launch(
            &format!("You are A.\n\nSOUL\n\n{just_do_it}{r1}\n\nHow you talk"),
            r1,
            "vol-1",
        );
        assert_ne!(a.contract(), c.contract());
        // Omitting just-do-it (as on unattended full-access turns) naturally diverges contract().
        let d = base_launch(&format!("You are A.{r1}\n\nHow you talk"), r1, "vol-1");
        assert_ne!(a.contract(), d.contract());
    }

    #[test]
    fn stderr_tail_bounds_bytes_and_preserves_utf8_boundaries() {
        let mut tail = StderrTail::default();
        tail.push(b"HEAD_DROP_ME");
        // Push > STDERR_TAIL_MAX_BYTES with multi-byte UTF-8 emojis so front-truncation splits a
        // 4-byte sequence cleanly.
        let unit = "😀한글";
        for _ in 0..700 {
            tail.push(unit.as_bytes());
        }
        tail.push(b"END_MARKER");
        let snap = tail.snapshot();
        assert!(tail.bytes.len() <= STDERR_TAIL_MAX_BYTES);
        assert!(!snap.contains("HEAD_DROP_ME"));
        assert!(snap.ends_with("END_MARKER"));
        assert!(!snap.contains('\u{FFFD}'));
    }

    #[cfg(unix)]
    #[test]
    fn format_early_exit_error_matches_host_fault_engine_exit_shape() {
        use std::os::unix::process::ExitStatusExt;

        let exited_3 = ExitStatus::from_raw(3 << 8);
        let msg = format_early_exit_error(Some(exited_3), "  fatal: disk quota exceeded\n");
        assert_eq!(
            msg,
            "claude exited 3 before result: fatal: disk quota exceeded"
        );
        assert_eq!(
            crate::host_fault::host_fault_of(&msg, Some("exit_before_result")),
            Some(crate::host_fault::HostFault::DiskFull)
        );

        let killed_9 = ExitStatus::from_raw(rustix::process::Signal::KILL.as_raw());
        let sig_msg = format_early_exit_error(Some(killed_9), "");
        assert_eq!(sig_msg, "claude exited null (signal SIGKILL) before result");
        assert_eq!(
            crate::host_fault::host_fault_of(&sig_msg, Some("exit_before_result")),
            Some(crate::host_fault::HostFault::OutOfRoom)
        );

        // Long stderr is trimmed to its last 300 characters (`claude.ts:1723`).
        let long_stderr = format!("{}TAIL_SENTINEL", "a".repeat(500));
        let bounded = format_early_exit_error(Some(exited_3), &long_stderr);
        let after_colon = bounded
            .strip_prefix("claude exited 3 before result: ")
            .unwrap();
        assert_eq!(crate::js::utf16_len(after_colon), 300);
        assert!(after_colon.ends_with("TAIL_SENTINEL"));

        // Stderr tail mentioning sign-in must NOT trigger `HostFault::SignedOut` (head-only rule).
        let signed_tail =
            format_early_exit_error(Some(exited_3), "Not logged in · Please run /login");
        assert_eq!(
            crate::host_fault::host_fault_of(&signed_tail, Some("exit_before_result")),
            None
        );
    }

    #[cfg(unix)]
    fn pid_is_gone(raw: u32) -> bool {
        use rustix::io::Errno;
        use rustix::process::{Pid, test_kill_process};
        let Some(pid) = i32::try_from(raw).ok().and_then(Pid::from_raw) else {
            return true;
        };
        matches!(test_kill_process(pid), Err(Errno::SRCH))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_cli_tree_async_kills_sigterm_trapping_child_and_background_grandchild() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("orb-kill-tree-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pids_file = dir.join("pids.txt");
        let tmp_file = dir.join("pids.tmp");
        let script = dir.join("trap-and-spawn.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ntrap '' TERM\nsleep 30 &\ngc=$!\nprintf '%s %s\\n' \"$$\" \"$gc\" > '{}'\nmv '{}' '{}'\nwhile :; do sleep 1; done\n",
                tmp_file.display(),
                tmp_file.display(),
                pids_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cmd = tokio::process::Command::new(&script);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        let mut child = cmd.spawn().unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !pids_file.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "script did not record grandchild PID"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let raw = std::fs::read_to_string(&pids_file).unwrap();
        let mut parts = raw.split_whitespace();
        let child_pid: u32 = parts.next().unwrap().parse().unwrap();
        let grandchild_pid: u32 = parts.next().unwrap().parse().unwrap();
        assert!(!pid_is_gone(child_pid), "child should be alive before kill");
        assert!(
            !pid_is_gone(grandchild_pid),
            "grandchild should be alive before kill"
        );

        let stopped = kill_cli_tree_async(&mut child, Duration::from_millis(120)).await;
        assert!(stopped, "kill_cli_tree_async should confirm group stopped");
        assert!(pid_is_gone(child_pid), "child PID must be dead after kill");
        assert!(
            pid_is_gone(grandchild_pid),
            "grandchild PID must be dead (no orphan left behind)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn approval_mode_maps_permission_mode_and_diverges_warm_contract() {
        assert_eq!(claude_permission_mode("full"), "bypassPermissions");
        assert_eq!(claude_permission_mode("auto"), "auto");
        assert_eq!(claude_permission_mode("edits"), "acceptEdits");
        assert_eq!(claude_permission_mode("ask"), "default");
        assert_eq!(claude_permission_mode("custom"), "default");

        let make = |mode: &str| TurnLaunch {
            instance: ClaudeInstance {
                instance_id: "claude".to_owned(),
                cli: PathBuf::from("/fake/fake-claude-cli.ts"),
                env: HashMap::new(),
            },
            session: Session::Resume("S-1".to_owned()),
            model: "claude-sonnet-5".to_owned(),
            cwd: PathBuf::from("/tmp/work"),
            approval_mode: mode.to_owned(),
            bot_settings_file: None,
            hooks: None,
            permission: Some(crate::claude::PermissionLaunch {
                bot_id: "b1".to_owned(),
                thread_id: "t1".to_owned(),
                proxy_exe: PathBuf::from("/fake/launch-isolated-server"),
                proxy_subcommand: "omb-permission-proxy".to_owned(),
            }),
            mcp_http_servers: Vec::new(),
            prompt: "hi".to_owned(),
            system_stable: "You are A.".to_owned(),
            system_roster: String::new(),
            system_volatile: String::new(),
            mention_turn: false,
        };
        let c_full = make("full").contract();
        let c_auto = make("auto").contract();
        let c_edits = make("edits").contract();
        let c_ask = make("ask").contract();
        let c_custom = make("custom").contract();
        assert_ne!(c_full, c_auto);
        assert_ne!(c_auto, c_edits);
        assert_ne!(c_edits, c_ask);
        assert_ne!(c_full, c_ask);
        assert_eq!(c_ask, c_custom);
    }
}
