//! Whether an engine's `agents` tool server came up (`server/drivers/team-tools.ts`).
//!
//! Claude Code's `system/init` lists each MCP server's start-up state in `mcp_servers`, and Codex
//! sends it as `mcpServer/startupStatus/updated`. The `agents` server is a bot's only way to reach
//! other bots; when it failed, the chat says so.
//!
//! Replayed against answers recorded from the original (`scripts/record-k003.mjs`).

use serde_json::{Value, json};

use crate::js::Obj;

/// `TEAM_TOOLS_FAILED` (`server/drivers/team-tools.ts:2`).
pub const TEAM_TOOLS_FAILED: &str = "This bot's team tools didn't connect, so it couldn't reach other bots this time. They reconnect on your next message.";

/// `{ name, status }` of a server as the original reads it: anything that is no object (an array
/// is one, but has neither) has neither.
fn name_and_status(server: &Value) -> (Option<&Value>, Option<&Value>) {
    match server.as_object() {
        Some(record) => (record.get("name"), record.get("status")),
        None => (None, None),
    }
}

/// `teamToolsFailed` (`server/drivers/team-tools.ts:6-9`): this server is `agents` and failed.
pub fn team_tools_failed(server: &Value) -> bool {
    let (name, status) = name_and_status(server);
    name.and_then(Value::as_str) == Some("agents")
        && status.and_then(Value::as_str) == Some("failed")
}

/// `failedCustomMcp` (`server/drivers/team-tools.ts:12-19`): the servers of `custom` that
/// `system/init` lists as failed, as `{ mcpFailed: [...] }`, or `{}` when none (or when `servers`
/// is no list, or there is no `custom`).
pub fn failed_custom_mcp(servers: &Value, custom: Option<&Obj>) -> Obj {
    let (Some(servers), Some(custom)) = (servers.as_array(), custom) else {
        return Obj::new();
    };
    let failed: Vec<&str> = servers
        .iter()
        .filter_map(|server| {
            let (name, status) = name_and_status(server);
            let name = name.and_then(Value::as_str)?;
            (status.and_then(Value::as_str) == Some("failed") && custom.contains_key(name))
                .then_some(name)
        })
        .collect();
    let mut out = Obj::new();
    if !failed.is_empty() {
        out.insert("mcpFailed".into(), json!(failed));
    }
    out
}
