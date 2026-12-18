//! The `claudeAgent` engine: turns of the `claude` CLI over its stream-json surface.
//!
//! The CLI is an external program, as it is for the original (which starts it through the Agent SDK).
//! A thread's process is started with its session (`--session-id` the first time, `--resume` after),
//! handed each turn's words on stdin, and its stdout frames are read as they arrive. It is kept
//! between the thread's turns as the original keeps it (`server/drivers/session-idle.ts`, per-chat):
//! the next turn is written to the same process while what it was started with still holds, and an
//! idle one is closed after the idle time or when more are idle than the place keeps.
//!
//! Ported: the launch, the session, keeping a process between turns, and the frames a plain turn
//! produces (`system/init`, `assistant` text and tool calls, `user` tool results, `result`).
//!
//! **Not ported: what the engine is given.** The original starts the CLI with its full system prompt,
//! a note that changes from turn to turn, its MCP servers (`agents`, `phone`, `data`, `ogb`), its hooks
//! and settings, `--autocompact` and an environment of its own; none of that is here, nor steering,
//! images, compaction, sign-in and limit recovery, engines started ahead of a first message, or the
//! memory-pressure rules of the idle time. So a turn is run here only on the verification fixture
//! ([`ClaudeInstance::launch_is_ported`]), whose replies do not depend on what it is given, and only
//! at Full access, the one level that needs no approval round trip.

pub mod background;
pub mod broker;
mod frames;
mod pool;
mod session;
mod temp;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

pub use background::{BackgroundTextOutcome, BackgroundUsage};
pub use broker::{
    AskBehavior, AskKind, AskResolutionSource, BrokerAsk, PermissionBroker,
    broker_socket_candidates, permission_socket_path,
};
pub use frames::{CliFrame, FrameAck, parse_frame};
pub use pool::{IdlePolicy, SessionPool, box_memory_bytes};
pub use session::{
    CLI_KILL_GRACE, LiveSession, STDERR_TAIL_MAX_BYTES, claude_permission_mode,
    kill_cli_tree_async, kill_cli_tree_sync,
};
pub use temp::create_private_temp_dir;

#[derive(Debug, Clone)]
pub struct ClaudeInstance {
    pub instance_id: String,
    pub cli: PathBuf,
    /// The environment the CLI runs in.
    pub env: HashMap<String, String>,
}

/// The original's own stand-in for the CLI (`server/testing/fake-claude-cli.ts`).
const FIXTURE_CLI: &str = "fake-claude-cli.ts";

impl ClaudeInstance {
    /// Whether this instance points at the verification fixture CLI (`fake-claude-cli.ts`).
    pub fn is_fixture(&self) -> bool {
        self.cli.file_name().and_then(|name| name.to_str()) == Some(FIXTURE_CLI)
    }

    /// Whether a turn on this instance runs here. Always true for the verification fixture, and
    /// also enabled for configured real `claudeAgent` CLIs when `OMB_ALLOW_REAL_ENGINE=1` is set.
    pub fn launch_is_ported(&self) -> bool {
        self.is_fixture() || self.env.get("OMB_ALLOW_REAL_ENGINE").map(String::as_str) == Some("1")
    }
}

pub enum Session {
    New(String),
    Resume(String),
}

/// A person's Stop for one turn: asked once, and heard by whoever runs the turn's process.
#[derive(Default)]
pub struct StopSignal {
    requested: AtomicBool,
    heard: tokio::sync::Notify,
}

impl StopSignal {
    pub fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
        self.heard.notify_one();
    }

    pub fn requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    /// Returns once the turn has been asked to stop.
    pub(super) async fn wait(&self) {
        while !self.requested() {
            self.heard.notified().await;
        }
    }
}

/// Hook callback wiring handed into a Claude turn (`integrations.hooks` + `hookTokenFile`,
/// `server/drivers/claude.ts:408-411,1168-1192`).
#[derive(Debug, Clone)]
pub struct HookLaunch {
    /// Loopback server base URL (`OMB_HOOK_URL`, e.g. `http://127.0.0.1:8080`).
    pub url: String,
    /// Per-thread/grant capability bearer written to [`Self::token_file`] (`0o600`), never logged
    /// or placed in `env` or `contract`.
    pub token: String,
    /// `<data_dir>/hook-tokens/<sha256(botId + "\0" + threadId)[..24]>/token` (`OMB_HOOK_TOKEN_FILE`).
    pub token_file: PathBuf,
    /// Executable invoked by `--settings` `hooks` (`launch-isolated-server`).
    pub helper_exe: PathBuf,
    /// Subcommand passed to [`Self::helper_exe`] (`"omb-hook"`).
    pub helper_subcommand: String,
}

/// Permission & question MCP server (`ogb`) launch wiring (`server/drivers/claude.ts:1146-1162`).
#[derive(Debug, Clone)]
pub struct PermissionLaunch {
    pub bot_id: String,
    pub thread_id: String,
    /// Pure-Rust executable (`launch-isolated-server`).
    pub proxy_exe: PathBuf,
    /// Subcommand passed to [`Self::proxy_exe`] (`"omb-permission-proxy"`).
    pub proxy_subcommand: String,
}

/// Streamable HTTP MCP server mount handed into `--mcp-config` (`server/drivers/own-mcp-http.ts`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpHttpMount {
    /// Server name (e.g. `"agents"`, `"data"`), mounted as `mcpServers[name]` and `mcp__<name>`.
    pub name: String,
    /// Loopback URL (e.g. `http://127.0.0.1:<port>/api/internal/mcp-http/<name>`).
    pub url: String,
    /// Turn-scoped capability bearer sent in `Authorization: Bearer <token>`.
    pub token: String,
}

pub struct TurnLaunch {
    pub instance: ClaudeInstance,
    pub session: Session,
    pub model: String,
    pub cwd: PathBuf,
    /// Effective approval mode for this turn (`"full"`, `"auto"`, `"edits"`, `"ask"`, `"custom"`),
    /// mapped to `--permission-mode` (`server/drivers/claude.ts:1006-1010`).
    pub approval_mode: String,
    /// Optional bot-level `.claude/settings.json` (`botSettingsFile(bot)` in `server/workspace.ts:98`).
    pub bot_settings_file: Option<PathBuf>,
    /// Hook callback integration when `OMB_HOOKS !== "0"` and a hook helper executable is configured.
    pub hooks: Option<HookLaunch>,
    /// Permission & question broker (`ogb` MCP server) wiring when configured.
    pub permission: Option<PermissionLaunch>,
    /// Streamable HTTP MCP servers (`agents`, `data`, etc.) mounted into `--mcp-config`.
    pub mcp_http_servers: Vec<McpHttpMount>,
    /// The turn's text: the clock line and the person's words.
    pub prompt: String,
    /// The stable half of the system prompt (`buildSystemPrompt().stable`), passed via
    /// `--append-system-prompt-file` when launching a new CLI process (`server/drivers/claude.ts:1248`).
    /// Since B1-2 includes `just-do-it` (`JUST_DO_IT_PROMPT`) for attended Full-access turns and
    /// omits it for unattended turns, `keyed_stable` itself differentiates attended vs unattended
    /// turns without a separate `unattended` flag in [`Self::contract`] (ADR-029).
    pub system_stable: String,
    /// The team roster slice inside `system_stable` (`buildSystemPrompt().roster`), excluded from
    /// [`Self::contract`] via `keyed_stable` (`server/drivers/prompt-split.ts:115-118`).
    pub system_roster: String,
    /// The volatile half of the system prompt (`buildSystemPrompt().volatile`), delivered via
    /// `<system-reminder>` (`withVolatileNote`, B1-4).
    pub system_volatile: String,
    /// `mentionTurn` (`server/index.ts:8347`): true when the user `@`-tagged a reachable teammate,
    /// forcing volatile delivery on a warm process (B1-4).
    pub mention_turn: bool,
}
