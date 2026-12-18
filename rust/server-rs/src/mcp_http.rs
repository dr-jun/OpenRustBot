//! Pure-Rust Streamable HTTP MCP servers (`/api/internal/mcp-http/{agents,data,browser,computer,email,device}`).
//!
//! Port of `server/routes/own-mcp-http.ts`, `server/harness-mcp-request.ts`, and
//! `server/drivers/agents-mcp.ts`, running tool calls directly in-process against [`App`] without
//! spawning stdio Node proxy processes or making outbound network calls.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::agents_usage_tool::usage_limits_request;
use crate::internal_cap::{CapabilityKind, InternalCapability};
use crate::js::{
    Obj, get, get_i64, get_str, iso, now_ms, obj, stringify_raw, trim, truthy, utf16_len,
};
use crate::memory_forget::forget_in_notes_plain;
use crate::memory_store::{MEMORY_INDEX, parse_memory_path, read_memory_doc};
use crate::memory_upkeep::entries::passage_matcher;
use crate::peer_reach::reach_refusal;
use crate::redact::redact_secrets_in_text;
use crate::roster::can_reach;
use crate::skills::list_staged_skill_listings;
use crate::team_memory::{ResolveAnswer, TEAM_MEMORY_KINDS, TeamMemoryInput, TeamMemorySource};
use crate::turn::{App, DirectSend, start_turn};
use crate::usage_ledger::{
    CapStops, UsageCapLimits, day_key, effective_server_caps, month_key, server_usage_totals,
    usage_file_for,
};
use crate::visibility::{StoredVisibility, same_audience};
use crate::wire::approval_mode_for;
use crate::workspace::{
    ensure_workspace, is_memory_seed, list_memory_topics, memory_date, workspace_dir,
};

/// Maximum incoming JSON-RPC request body (`server/harness-mcp-request.ts:9`): 1 MiB.
pub const MAX_INPUT_BYTES: usize = 1_048_576;

/// Maximum outgoing JSON-RPC payload (`server/harness-mcp-request.ts:10`): 16 MiB.
pub const MAX_OUTPUT_BYTES: usize = 16_777_216;

/// Maximum in-memory CSV/JSON source file size read by `data_query` (2 MiB).
const MAX_DATA_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum rows returned by `data_query`.
const DATA_QUERY_MAX_ROWS: usize = 500;
const DATA_QUERY_DEFAULT_ROWS: usize = 50;
const DATA_QUERY_MAX_BYTES: usize = 32 * 1024;

/// Server version reported in MCP `initialize.result.serverInfo.version`.
const SERVER_VERSION: &str = "0.1.177";

/// Default MCP protocol version when `initialize.params.protocolVersion` is absent.
const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

/// Maximum coordination nesting depth before `coordinate_bots` refuses to prevent loops.
const MAX_COORDINATION_DEPTH: u32 = 4;

/// Supported built-in Streamable HTTP MCP servers (`/api/internal/mcp-http/<name>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum McpServerKind {
    Agents,
    Data,
    Browser,
    Computer,
    Email,
    Device,
}

impl McpServerKind {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "agents" => Some(Self::Agents),
            "data" => Some(Self::Data),
            "browser" => Some(Self::Browser),
            "computer" => Some(Self::Computer),
            "email" => Some(Self::Email),
            "device" => Some(Self::Device),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agents => "agents",
            Self::Data => "data",
            Self::Browser => "browser",
            Self::Computer => "computer",
            Self::Email => "email",
            Self::Device => "device",
        }
    }

    pub const fn capability_kind(self) -> CapabilityKind {
        match self {
            Self::Agents => CapabilityKind::Agents,
            Self::Data => CapabilityKind::Data,
            Self::Browser => CapabilityKind::Browser,
            Self::Computer => CapabilityKind::Computer,
            Self::Email => CapabilityKind::Email,
            Self::Device => CapabilityKind::Device,
        }
    }
}

/// HTTP-level result of processing one Streamable HTTP MCP JSON-RPC request or batch.
#[derive(Debug, Clone, PartialEq)]
pub enum McpHttpResponse {
    /// Every frame was a notification (or batch was empty): reply with `202 Accepted` empty body.
    Accepted,
    /// Single JSON-RPC reply object or non-empty JSON-RPC batch reply array: reply with `200 OK`.
    Json(Value),
}

struct ToolOutcome {
    text: String,
    is_error: bool,
}

impl ToolOutcome {
    fn ok_json(value: Value) -> Self {
        Self {
            text: stringify_raw(&value),
            is_error: false,
        }
    }

    fn err(message: impl Into<String>) -> Self {
        Self {
            text: message.into(),
            is_error: true,
        }
    }
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

fn rpc_failure(id: Value, method: Option<&str>, message: impl Into<String>, code: i64) -> Value {
    let message = message.into();
    if method == Some("tools/call") {
        rpc_ok(
            id,
            json!({
                "content": [{ "type": "text", "text": message }],
                "isError": true,
            }),
        )
    } else {
        rpc_error(id, code, message)
    }
}

fn valid_rpc_id(id: &Value) -> bool {
    matches!(id, Value::Null | Value::Number(_) | Value::String(_))
}

/// Dispatches a parsed JSON-RPC 2.0 request object or batch array for `kind` under `cap`.
pub fn handle_rpc(
    app: &Arc<App>,
    kind: McpServerKind,
    cap: &InternalCapability,
    body: &Value,
) -> McpHttpResponse {
    let is_batch = body.is_array();
    let frames: Vec<&Value> = match body {
        Value::Array(items) => items.iter().collect(),
        single => vec![single],
    };

    let mut sent_bytes: usize = 0;
    let mut replies: Vec<Value> = Vec::new();
    for frame in frames {
        let Some(reply) = handle_frame(app, kind, cap, frame) else {
            continue;
        };
        let encoded_len = stringify_raw(&reply).len();
        let kept = if sent_bytes.saturating_add(encoded_len) > MAX_OUTPUT_BYTES {
            let id = frame
                .as_object()
                .and_then(|m| m.get("id"))
                .filter(|v| valid_rpc_id(v))
                .cloned()
                .unwrap_or(Value::Null);
            let method = frame
                .as_object()
                .and_then(|m| m.get("method"))
                .and_then(Value::as_str);
            rpc_failure(
                id,
                method,
                format!("The {} answer exceeded the size limit.", kind.as_str()),
                -32603,
            )
        } else {
            reply
        };
        sent_bytes = sent_bytes.saturating_add(stringify_raw(&kept).len());
        replies.push(kept);
    }

    if replies.is_empty() {
        McpHttpResponse::Accepted
    } else if is_batch {
        McpHttpResponse::Json(Value::Array(replies))
    } else {
        McpHttpResponse::Json(replies.into_iter().next().unwrap_or(Value::Null))
    }
}

fn handle_frame(
    app: &Arc<App>,
    kind: McpServerKind,
    cap: &InternalCapability,
    frame: &Value,
) -> Option<Value> {
    let Some(map) = frame.as_object() else {
        return Some(rpc_error(Value::Null, -32600, "Invalid request."));
    };
    let has_id = map.contains_key("id");
    let method = map.get("method").and_then(Value::as_str);
    if !has_id {
        // Notification (or empty frame without an id): produce no JSON-RPC reply.
        return None;
    }
    let id = map.get("id").cloned().unwrap_or(Value::Null);
    if !valid_rpc_id(&id) {
        return Some(rpc_error(Value::Null, -32600, "Invalid request."));
    }
    if map.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(rpc_error(Value::Null, -32600, "Invalid request."));
    }
    let Some(method) = method else {
        return Some(rpc_error(Value::Null, -32600, "Invalid request."));
    };
    let params = map
        .get("params")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    match method {
        "initialize" => {
            let asked = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            Some(rpc_ok(
                id,
                json!({
                    "protocolVersion": asked,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": format!("openmausbot-{}", kind.as_str()),
                        "version": SERVER_VERSION,
                    },
                }),
            ))
        }
        "notifications/initialized" | "notifications/cancelled" => None,
        "ping" => Some(rpc_ok(id, json!({}))),
        "tools/list" => Some(rpc_ok(id, json!({ "tools": tools_for_kind(kind) }))),
        "tools/call" => {
            let Some(name) = params
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Some(rpc_error(id, -32602, "Missing tool name."));
            };
            let args = match params.get("arguments") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(obj)) => obj.clone(),
                Some(_) => {
                    return Some(rpc_error(id, -32602, "Tool arguments must be an object."));
                }
            };
            match dispatch_tool(app, kind, cap, name, &args) {
                Some(outcome) => Some(rpc_ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": outcome.text }],
                        "isError": outcome.is_error,
                    }),
                )),
                None => Some(rpc_error(id, -32602, format!("Unknown tool: {name}"))),
            }
        }
        other => Some(rpc_error(id, -32601, format!("Method not found: {other}"))),
    }
}

// ---------------------------------------------------------------------------
// Tool definitions (`tools/list`)
// ---------------------------------------------------------------------------

fn tool_def(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": properties,
            "required": required,
        },
    })
}

fn tools_for_kind(kind: McpServerKind) -> Vec<Value> {
    match kind {
        McpServerKind::Agents => agents_tool_definitions(),
        McpServerKind::Data => data_tool_definitions(),
        McpServerKind::Browser => browser_tool_definitions(),
        McpServerKind::Computer => computer_tool_definitions(),
        McpServerKind::Email => email_tool_definitions(),
        McpServerKind::Device => device_tool_definitions(),
    }
}

fn agents_tool_definitions() -> Vec<Value> {
    vec![
        tool_def(
            "list_bots",
            "List visible bots (id, name, title, section, approvalMode, busy).",
            json!({
                "include_self": { "type": "boolean", "description": "Include the calling bot (default true)." },
            }),
            &[],
        ),
        tool_def(
            "list_threads",
            "List threads/tasks for the calling bot, newest first.",
            json!({
                "page": { "type": "integer", "minimum": 1, "description": "Page number (default 1)." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Items per page (default 100)." },
            }),
            &[],
        ),
        tool_def(
            "rename_thread",
            "Rename the calling thread (or another thread owned by this bot).",
            json!({
                "title": { "type": "string", "minLength": 1, "maxLength": 80, "description": "New short thread title." },
                "thread_id": { "type": "string", "description": "Optional thread id belonging to this bot; defaults to the current thread." },
            }),
            &["title"],
        ),
        tool_def(
            "memory_search",
            "Search the calling bot's workspace memory files (MEMORY.md, memory/*.md, memory/log/*.md).",
            json!({
                "query": { "type": "string", "description": "Search words to match across memory files. Omit to list recent entries." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum hits to return (default 20)." },
            }),
            &[],
        ),
        tool_def(
            "memory_save",
            "Append and journal a verified note into the calling bot's workspace memory.",
            json!({
                "text": { "type": "string", "minLength": 1, "maxLength": 1000, "description": "Fact or note to remember." },
                "path": { "type": "string", "description": "Memory file path (default MEMORY.md)." },
                "until": { "type": "string", "description": "Optional YYYY-MM-DD expiry date for temporary notes." },
            }),
            &["text"],
        ),
        tool_def(
            "memory_forget",
            "Remove entries mentioning a passage from the calling bot's workspace memory.",
            json!({
                "query": { "type": "string", "description": "Words identifying the memory entries to forget." },
                "old_text": { "type": "string", "description": "Alias for query." },
            }),
            &[],
        ),
        tool_def(
            "team_memory",
            "Read or write department shared memory for the calling bot's section.",
            json!({
                "action": { "type": "string", "enum": ["list", "search", "save", "propose", "remove"], "description": "Operation to perform (default list, or save when name and detail are given)." },
                "query": { "type": "string", "description": "Optional search filter for list/search." },
                "kind": { "type": "string", "enum": ["person", "place", "decision", "term"], "description": "Entry kind for save/propose (default decision)." },
                "name": { "type": "string", "maxLength": 120, "description": "Short entry name for save/propose." },
                "detail": { "type": "string", "maxLength": 600, "description": "Entry detail for save/propose." },
                "aliases": { "type": "array", "items": { "type": "string" }, "description": "Optional aliases for save/propose." },
                "key": { "type": "string", "maxLength": 240, "description": "Optional stable key for save/propose." },
                "id": { "type": "string", "description": "Entry id for remove." },
            }),
            &[],
        ),
        tool_def(
            "skills_list",
            "List enabled and disabled skills and their SKILL.md paths for the calling bot.",
            json!({
                "query": { "type": "string", "maxLength": 300, "description": "Optional words to filter enabled skills." },
            }),
            &[],
        ),
        tool_def(
            "notifications_list",
            "List notifications for the calling bot.",
            json!({
                "unread_only": { "type": "boolean", "description": "Return only unread notifications (default false)." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Maximum notifications to return (default 50)." },
            }),
            &[],
        ),
        tool_def(
            "notifications_read",
            "Mark one notification or all notifications for the calling bot as read.",
            json!({
                "id": { "type": "string", "description": "Notification id to mark read." },
                "all": { "type": "boolean", "description": "Mark all notifications for this bot as read." },
            }),
            &[],
        ),
        tool_def(
            "usage_limits",
            "Read current spend/usage caps and UTC day/month totals from the usage ledger.",
            json!({
                "scope": { "type": "string", "enum": ["subscription", "bot"], "description": "Scope (default subscription)." },
                "period": { "type": "string", "enum": ["today", "month"], "description": "Bot scope period (default today)." },
                "thread": { "type": "string", "enum": ["this"], "description": "Bot scope only: restrict to this thread." },
            }),
            &[],
        ),
        tool_def(
            "trigger_info",
            "List routines, webhooks, and app triggers configured for this bot.",
            json!({
                "action": { "type": "string", "enum": ["list", "events"], "description": "list (default) or events." },
                "trigger_id": { "type": "string", "description": "Optional trigger id to filter to." },
            }),
            &[],
        ),
        tool_def(
            "what_changed",
            "Summarize recent messages and digest activity in the calling thread (or compare text edits).",
            json!({
                "thread_id": { "type": "string", "description": "Optional thread id owned by this bot; defaults to current thread." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Maximum recent messages to summarize (default 20)." },
                "since_ms": { "type": "integer", "minimum": 0, "description": "Only include messages at or after this epoch ms timestamp." },
                "original_text": { "type": "string", "description": "Optional original text for inline diff." },
                "edited_text": { "type": "string", "description": "Optional edited text for inline diff." },
            }),
            &[],
        ),
        tool_def(
            "create_options_card",
            "Append an interactive passive options card message into the calling thread.",
            json!({
                "title": { "type": "string", "minLength": 1, "maxLength": 120 },
                "subtitle": { "type": "string", "maxLength": 1000 },
                "options": {
                    "type": "array",
                    "minItems": 2,
                    "maxItems": 6,
                    "items": { "type": "string", "minLength": 1, "maxLength": 120 },
                },
            }),
            &["title", "options"],
        ),
        tool_def(
            "post_to_thread",
            "Post a note into an open thread owned by this bot or a reachable teammate.",
            json!({
                "thread_id": { "type": "string", "minLength": 1, "description": "Target thread id." },
                "message": { "type": "string", "minLength": 1, "maxLength": 8000, "description": "Note text to append." },
                "delivery_id": { "type": "string", "maxLength": 100, "description": "Optional idempotency key." },
            }),
            &["thread_id", "message"],
        ),
        tool_def(
            "coordinate_bots",
            "Dispatch a peer-ask turn to 1-4 reachable teammate bots (enforcing visibility and preventing self-loops).",
            json!({
                "bot_ids": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 4,
                    "items": { "type": "string", "minLength": 1 },
                    "description": "Reachable teammate bot ids or names.",
                },
                "bot_id": { "type": "string", "description": "Single teammate bot id or name (convenience alias for bot_ids)." },
                "message": { "type": "string", "minLength": 1, "maxLength": 12000, "description": "Question or task brief for the teammate." },
                "reason": { "type": "string", "maxLength": 200, "description": "Optional short reason shown on the handoff." },
                "thread": { "type": "string", "description": "standing (default), new, or an existing target thread id." },
                "title": { "type": "string", "maxLength": 80, "description": "Optional title when thread is \"new\"." },
            }),
            &["message"],
        ),
    ]
}

fn data_tool_definitions() -> Vec<Value> {
    vec![
        tool_def(
            "data_tables",
            "List tables and saved result cards in this bot's Data sheet.",
            json!({}),
            &[],
        ),
        tool_def(
            "data_describe",
            "Return columns, row counts, and metadata for a table or saved result card in this bot's Data sheet.",
            json!({
                "table": { "type": "string", "minLength": 1, "description": "Table name in the Data sheet." },
                "target": { "type": "string", "minLength": 1, "description": "Alias for table name." },
                "id": { "type": "string", "description": "Saved card id (c_N)." },
            }),
            &[],
        ),
        tool_def(
            "data_query",
            "Execute a safe read-only filter or query against a table in this bot's Data sheet.",
            json!({
                "table": { "type": "string", "description": "Table name to query." },
                "sql": { "type": "string", "description": "Read-only SQL (SHOW TABLES, DESCRIBE <table>, or SELECT ... FROM <table> [WHERE ...] [LIMIT N])." },
                "filter": { "type": "object", "description": "Column equality/substring filters." },
                "columns": { "type": "array", "items": { "type": "string" }, "description": "Optional column subset to return." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Maximum rows to return (default 50)." },
                "offset": { "type": "integer", "minimum": 0, "description": "Starting row offset (default 0)." },
            }),
            &[],
        ),
    ]
}

fn browser_tool_definitions() -> Vec<Value> {
    vec![
        tool_def(
            "browser_status",
            "Inspect built-in browser availability and profile status for this bot.",
            json!({}),
            &[],
        ),
        tool_def(
            "browser_evidence_list",
            "List captured browser evidence files stored for this thread.",
            json!({}),
            &[],
        ),
    ]
}

fn computer_tool_definitions() -> Vec<Value> {
    vec![
        tool_def(
            "computer_status",
            "Inspect assigned cloud/team computer configuration and human-control hold state for this bot.",
            json!({}),
            &[],
        ),
        tool_def(
            "computer_list",
            "List configured team computers and their current control status.",
            json!({}),
            &[],
        ),
    ]
}

fn email_tool_definitions() -> Vec<Value> {
    vec![
        tool_def(
            "email_status",
            "Inspect configured mailbox connection state (read-only, no outbound network calls).",
            json!({}),
            &[],
        ),
        tool_def(
            "email_accounts_list",
            "List configured email mailbox accounts (credentials redacted).",
            json!({}),
            &[],
        ),
    ]
}

fn device_tool_definitions() -> Vec<Value> {
    vec![
        tool_def(
            "phone_list",
            "List paired phones, their platform, capabilities, and online status.",
            json!({}),
            &[],
        ),
        tool_def(
            "phone_status",
            "Inspect status and capabilities for a specific paired phone (or the most recently seen phone).",
            json!({
                "phone": { "type": "string", "maxLength": 100, "description": "Optional phone name or key." },
            }),
            &[],
        ),
    ]
}

// ---------------------------------------------------------------------------
// Tool dispatch
// ---------------------------------------------------------------------------

fn dispatch_tool(
    app: &Arc<App>,
    kind: McpServerKind,
    cap: &InternalCapability,
    name: &str,
    args: &Map<String, Value>,
) -> Option<ToolOutcome> {
    match kind {
        McpServerKind::Agents => match name {
            "list_bots" => Some(tool_list_bots(app, cap, args)),
            "list_threads" => Some(tool_list_threads(app, cap, args)),
            "rename_thread" => Some(tool_rename_thread(app, cap, args)),
            "memory_search" => Some(tool_memory_search(app, cap, args)),
            "memory_save" => Some(tool_memory_save(app, cap, args)),
            "memory_forget" => Some(tool_memory_forget(app, cap, args)),
            "team_memory" => Some(tool_team_memory(app, cap, args)),
            "skills_list" => Some(tool_skills_list(app, cap, args)),
            "notifications_list" => Some(tool_notifications_list(app, cap, args)),
            "notifications_read" => Some(tool_notifications_read(app, cap, args)),
            "usage_limits" => Some(tool_usage_limits(app, cap, args)),
            "trigger_info" => Some(tool_trigger_info(app, cap, args)),
            "what_changed" => Some(tool_what_changed(app, cap, args)),
            "create_options_card" => Some(tool_create_options_card(app, cap, args)),
            "post_to_thread" => Some(tool_post_to_thread(app, cap, args)),
            "coordinate_bots" => Some(tool_coordinate_bots(app, cap, args)),
            _ => None,
        },
        McpServerKind::Data => match name {
            "data_tables" => Some(tool_data_tables(app, cap)),
            "data_describe" => Some(tool_data_describe(app, cap, args)),
            "data_query" => Some(tool_data_query(app, cap, args)),
            _ => None,
        },
        McpServerKind::Browser => match name {
            "browser_status" => Some(tool_browser_status(app, cap)),
            "browser_evidence_list" => Some(tool_browser_evidence_list(app, cap)),
            _ => None,
        },
        McpServerKind::Computer => match name {
            "computer_status" => Some(tool_computer_status(app, cap)),
            "computer_list" => Some(tool_computer_list(app)),
            _ => None,
        },
        McpServerKind::Email => match name {
            "email_status" => Some(tool_email_status(app)),
            "email_accounts_list" => Some(tool_email_accounts_list(app)),
            _ => None,
        },
        McpServerKind::Device => match name {
            "phone_list" => Some(tool_phone_list(app)),
            "phone_status" => Some(tool_phone_status(app, args)),
            _ => None,
        },
    }
}

// ---------------------------------------------------------------------------
// `agents` server tools
// ---------------------------------------------------------------------------

fn bot_is_busy(bot: &Obj) -> bool {
    truthy(get(bot, "busy"))
        || bot
            .get("tasks")
            .and_then(Value::as_array)
            .is_some_and(|tasks| {
                tasks
                    .iter()
                    .filter_map(Value::as_object)
                    .any(|t| truthy(get(t, "busy")))
            })
}

fn tool_list_bots(app: &App, cap: &InternalCapability, args: &Map<String, Value>) -> ToolOutcome {
    let include_self = args
        .get("include_self")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let store = app.store();
    let Some(me) = store.bot(&cap.bot_id) else {
        return ToolOutcome::err("calling bot no longer exists");
    };
    let me_vis = StoredVisibility::from_bot(me);
    let mut bots = Vec::new();
    for bot in &store.bots {
        if truthy(get(bot, "hidden")) {
            continue;
        }
        let id = get_str(bot, "id").unwrap_or("");
        if id.is_empty() {
            continue;
        }
        let is_self = id == cap.bot_id;
        if is_self && !include_self {
            continue;
        }
        if !is_self {
            let other_vis = StoredVisibility::from_bot(bot);
            if !same_audience(me_vis.as_value(), other_vis.as_value()) {
                continue;
            }
        }
        let mut entry = Obj::new();
        entry.insert("id".into(), json!(id));
        entry.insert("name".into(), json!(get_str(bot, "name").unwrap_or("")));
        entry.insert(
            "title".into(),
            get_str(bot, "title")
                .map(|s| Value::String(s.to_owned()))
                .unwrap_or(Value::Null),
        );
        entry.insert(
            "section".into(),
            json!(get_str(bot, "section").unwrap_or("")),
        );
        entry.insert("approvalMode".into(), approval_mode_for(bot));
        entry.insert("busy".into(), Value::Bool(bot_is_busy(bot)));
        entry.insert("self".into(), Value::Bool(is_self));
        if let Some(model) = bot
            .get("modelSelection")
            .and_then(|m| m.get("model"))
            .and_then(Value::as_str)
        {
            entry.insert("model".into(), json!(model));
        }
        bots.push(Value::Object(entry));
    }
    ToolOutcome::ok_json(json!({ "bots": bots }))
}

fn tool_list_threads(
    app: &App,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    let page = args
        .get("page")
        .and_then(Value::as_u64)
        .filter(|&p| p >= 1)
        .unwrap_or(1) as usize;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|l| l.clamp(1, 100) as usize)
        .unwrap_or(100);
    let store = app.store();
    let Some(bot) = store.bot(&cap.bot_id) else {
        return ToolOutcome::err("calling bot no longer exists");
    };
    let mut rows: Vec<(i64, Value)> = bot
        .get("tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|task| {
            let tid = get_str(task, "threadId").unwrap_or("");
            let updated_at = get_i64(task, "updatedAt")
                .or_else(|| get_i64(task, "createdAt"))
                .unwrap_or(0);
            let created_at = get_i64(task, "createdAt").unwrap_or(0);
            let row = json!({
                "threadId": tid,
                "title": get_str(task, "title").unwrap_or("Main chat"),
                "activity": get_str(task, "activity").unwrap_or("idle"),
                "busy": store.thread_busy(&cap.bot_id, tid),
                "unread": truthy(get(task, "unread")),
                "archived": truthy(get(task, "archived")),
                "current": tid == cap.thread_id,
                "createdAt": created_at,
                "updatedAt": updated_at,
            });
            (updated_at, row)
        })
        .collect();
    rows.sort_by_key(|a| std::cmp::Reverse(a.0));
    let total = rows.len();
    let start = (page - 1).saturating_mul(limit);
    let threads: Vec<Value> = rows
        .into_iter()
        .skip(start)
        .take(limit)
        .map(|(_, row)| row)
        .collect();
    ToolOutcome::ok_json(json!({
        "botId": cap.bot_id,
        "threads": threads,
        "total": total,
        "page": page,
        "pageSize": limit,
    }))
}

fn tool_rename_thread(
    app: &App,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    let raw_title = args.get("title").and_then(Value::as_str).unwrap_or("");
    let cleaned = trim(&redact_secrets_in_text(raw_title)).to_owned();
    if cleaned.is_empty() {
        return ToolOutcome::err(
            "rename_thread needs title: one short line saying what this thread is about.",
        );
    }
    if utf16_len(&cleaned) > 80 {
        return ToolOutcome::err("title must be at most 80 characters.");
    }
    let target_thread = args
        .get("thread_id")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cap.thread_id);

    let mut store = app.store();
    let Some(task) = store.task_by_thread(&cap.bot_id, target_thread).cloned() else {
        return ToolOutcome::err("target thread does not belong to this bot");
    };
    let previous = get_str(&task, "title").unwrap_or("").to_owned();
    let patch = obj(json!({ "title": cleaned, "titleManual": true }));
    if let Err(err) = store.patch_task(&cap.bot_id, target_thread, &patch) {
        return ToolOutcome::err(format!("Couldn't rename this thread: {err}"));
    }
    ToolOutcome::ok_json(json!({
        "ok": true,
        "threadId": target_thread,
        "title": cleaned,
        "previous": previous,
    }))
}

fn bot_memory_enabled(app: &App, bot_id: &str) -> Result<bool, String> {
    let store = app.store();
    let Some(bot) = store.bot(bot_id) else {
        return Err("calling bot no longer exists".to_owned());
    };
    Ok(get(bot, "memoryEnabled").and_then(Value::as_bool) != Some(false))
}

fn collect_memory_paths(data_dir: &Path, bot_id: &str) -> Vec<String> {
    let mut paths = vec![MEMORY_INDEX.to_owned()];
    for topic in list_memory_topics(data_dir, bot_id) {
        paths.push(format!("memory/{}", topic.name));
    }
    let log_dir = workspace_dir(data_dir, bot_id).join("memory").join("log");
    if let Ok(entries) = fs::read_dir(&log_dir) {
        let mut logs: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let rel = format!("memory/log/{name}");
                parse_memory_path(&rel).ok().map(|_| rel)
            })
            .collect();
        logs.sort();
        logs.reverse();
        paths.extend(logs);
    }
    paths
}

fn tool_memory_search(
    app: &App,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    match bot_memory_enabled(app, &cap.bot_id) {
        Ok(true) => {}
        Ok(false) => return ToolOutcome::err("Memory is disabled for this bot."),
        Err(err) => return ToolOutcome::err(err),
    }
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(trim)
        .unwrap_or("");
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(1, 50) as usize)
        .unwrap_or(20);
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|w| w.to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let matcher = if query.is_empty() {
        None
    } else {
        passage_matcher(query)
    };

    let data_dir = app.data_dir().to_path_buf();
    let paths = collect_memory_paths(&data_dir, &cap.bot_id);
    let mut hits = Vec::new();
    for path in paths {
        let Ok(doc) = read_memory_doc(&data_dir, &cap.bot_id, &path) else {
            continue;
        };
        if !doc.exists || (path == MEMORY_INDEX && is_memory_seed(&doc.text)) {
            continue;
        }
        for (idx, raw_line) in doc.text.lines().enumerate() {
            let line = trim(raw_line);
            if line.is_empty() || line.starts_with('#') || line == "---" {
                continue;
            }
            let matched = if query.is_empty() {
                true
            } else {
                let lower = line.to_lowercase();
                let all_terms = !terms.is_empty() && terms.iter().all(|t| lower.contains(t));
                all_terms || matcher.as_ref().is_some_and(|m| m.matches(line))
            };
            if matched {
                hits.push(json!({
                    "path": path,
                    "line": idx + 1,
                    "text": line,
                }));
                if hits.len() >= limit {
                    break;
                }
            }
        }
        if hits.len() >= limit {
            break;
        }
    }
    let total = hits.len();
    ToolOutcome::ok_json(json!({
        "query": query,
        "hits": hits,
        "total": total,
    }))
}

fn is_yyyy_mm_dd(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn tool_memory_save(app: &App, cap: &InternalCapability, args: &Map<String, Value>) -> ToolOutcome {
    match bot_memory_enabled(app, &cap.bot_id) {
        Ok(true) => {}
        Ok(false) => return ToolOutcome::err("Memory is disabled for this bot."),
        Err(err) => return ToolOutcome::err(err),
    }
    let raw_text = args.get("text").and_then(Value::as_str).unwrap_or("");
    let cleaned = trim(&redact_secrets_in_text(raw_text)).replace(['\r', '\n'], " ");
    if cleaned.is_empty() {
        return ToolOutcome::err("memory_save needs non-blank text.");
    }
    if utf16_len(&cleaned) > 1_000 {
        return ToolOutcome::err("memory_save text must be at most 1000 characters.");
    }
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(MEMORY_INDEX);
    if let Err(err) = parse_memory_path(path) {
        return ToolOutcome::err(err.message);
    }
    let until = match args.get("until").and_then(Value::as_str).map(trim) {
        Some("") | None => None,
        Some(date) if is_yyyy_mm_dd(date) => Some(date.to_owned()),
        Some(_) => return ToolOutcome::err("until must be YYYY-MM-DD."),
    };

    let data_dir = app.data_dir().to_path_buf();
    let language = {
        let store = app.store();
        store.language.clone()
    };
    if let Err(err) = ensure_workspace(&data_dir, &cap.bot_id, Some(&language)) {
        return ToolOutcome::err(format!("workspace error: {err}"));
    }
    let existing = match read_memory_doc(&data_dir, &cap.bot_id, path) {
        Ok(doc) => doc,
        Err(err) => return ToolOutcome::err(err.message),
    };
    let today = memory_date(now_ms(), &app.time_zone);
    let entry_line = match until {
        Some(until_day) => format!("- {today} (until {until_day}) · {cleaned}"),
        None => format!("- {today} · {cleaned}"),
    };
    let next_content = if !existing.exists
        || existing.text.trim().is_empty()
        || (path == MEMORY_INDEX && is_memory_seed(&existing.text))
    {
        format!("# Memory\n\n{entry_line}\n")
    } else if existing.text.ends_with('\n') {
        format!("{}{entry_line}\n", existing.text)
    } else {
        format!("{}\n{entry_line}\n", existing.text)
    };

    let written = app.memory_journal().journal_write(
        &data_dir,
        &cap.bot_id,
        path,
        &next_content,
        "bot",
        "memory_save",
        Some(&cap.thread_id),
        None,
    );
    match written {
        Ok((doc, _journal_entry)) => ToolOutcome::ok_json(json!({
            "ok": true,
            "path": doc.path,
            "entry": entry_line,
            "hash": doc.hash,
        })),
        Err(err) => ToolOutcome::err(err.message),
    }
}

fn tool_memory_forget(
    app: &App,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    match bot_memory_enabled(app, &cap.bot_id) {
        Ok(true) => {}
        Ok(false) => return ToolOutcome::err("Memory is disabled for this bot."),
        Err(err) => return ToolOutcome::err(err),
    }
    let passage = args
        .get("query")
        .or_else(|| args.get("old_text"))
        .or_else(|| args.get("text"))
        .and_then(Value::as_str)
        .map(trim)
        .unwrap_or("");
    if passage.is_empty() {
        return ToolOutcome::err("memory_forget needs query (or old_text) naming what to forget.");
    }
    let data_dir = app.data_dir().to_path_buf();
    let before_index = read_memory_doc(&data_dir, &cap.bot_id, MEMORY_INDEX)
        .ok()
        .filter(|d| d.exists)
        .map(|d| d.text);
    let matcher = passage_matcher(passage);
    let lower_passage = passage.to_lowercase();
    let removed =
        match forget_in_notes_plain(&data_dir, &app.time_zone, &cap.bot_id, now_ms(), |line| {
            matcher.as_ref().is_some_and(|m| m.matches(line))
                || line.to_lowercase().contains(&lower_passage)
        }) {
            Ok(list) => list,
            Err(err) => return ToolOutcome::err(err),
        };
    if !removed.is_empty()
        && let Ok(after_doc) = read_memory_doc(&data_dir, &cap.bot_id, MEMORY_INDEX)
        && before_index.as_deref() != Some(after_doc.text.as_str())
    {
        app.memory_journal().record_change(
            &data_dir,
            &cap.bot_id,
            MEMORY_INDEX,
            "bot",
            "memory_forget",
            Some(&cap.thread_id),
            before_index.as_deref(),
            Some(&after_doc.text),
        );
    }
    let count = removed.len();
    ToolOutcome::ok_json(json!({
        "ok": true,
        "query": passage,
        "forgotten": removed,
        "count": count,
    }))
}

fn tool_team_memory(app: &App, cap: &InternalCapability, args: &Map<String, Value>) -> ToolOutcome {
    let (bot_name, bot_section) = {
        let store = app.store();
        let Some(bot) = store.bot(&cap.bot_id) else {
            return ToolOutcome::err("calling bot no longer exists");
        };
        let name = get_str(bot, "name").unwrap_or("").to_owned();
        let section = get_str(bot, "section")
            .map(trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        (name, section)
    };
    let section_ref = bot_section.as_deref();
    let inferred_action = if args.contains_key("name") && args.contains_key("detail") {
        "save"
    } else {
        "list"
    };
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(inferred_action);

    match action {
        "list" | "search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .map(trim)
                .unwrap_or("")
                .to_lowercase();
            let mut entries = app.team_memory().list(section_ref, false);
            if !query.is_empty() {
                entries.retain(|entry| {
                    let Some(m) = entry.as_object() else {
                        return false;
                    };
                    let hit = |k: &str| {
                        m.get(k)
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.to_lowercase().contains(&query))
                    };
                    let alias_hit = m
                        .get("aliases")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .any(|a| a.to_lowercase().contains(&query))
                        });
                    hit("name") || hit("detail") || hit("key") || hit("kind") || alias_hit
                });
            }
            let count = entries.len();
            ToolOutcome::ok_json(json!({
                "section": bot_section.unwrap_or_default(),
                "entries": entries,
                "count": count,
            }))
        }
        "save" | "propose" => {
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .map(trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("decision");
            if !TEAM_MEMORY_KINDS.contains(&kind) {
                return ToolOutcome::err(format!(
                    "kind must be one of: {}",
                    TEAM_MEMORY_KINDS.join(", ")
                ));
            }
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .map(trim)
                .unwrap_or("");
            let detail = args
                .get("detail")
                .and_then(Value::as_str)
                .map(trim)
                .unwrap_or("");
            if name.is_empty() || detail.is_empty() {
                return ToolOutcome::err("team_memory save/propose needs name and detail.");
            }
            let aliases = args.get("aliases").and_then(Value::as_array).map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
            let key = args
                .get("key")
                .and_then(Value::as_str)
                .map(trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let input = TeamMemoryInput {
                kind: kind.to_owned(),
                name: name.to_owned(),
                detail: detail.to_owned(),
                aliases,
                key,
            };
            let source = TeamMemorySource {
                bot_id: cap.bot_id.clone(),
                bot_name,
                thread_id: cap.thread_id.clone(),
                at: now_ms(),
                message_id: None,
                turn_id: None,
                quote: None,
            };
            let mut tm = app.team_memory();
            let (mut entry, _) = match tm.propose(section_ref, &input, &source) {
                Ok(res) => res,
                Err(err) => return ToolOutcome::err(err.message().to_owned()),
            };
            let mut status = "proposed";
            if action == "save"
                && let Some(id) = get_str(&entry, "id").map(str::to_owned)
            {
                match tm.resolve(section_ref, &id, ResolveAnswer::Accept, None) {
                    Ok(_) => {
                        entry.insert("status".into(), json!("accepted"));
                        status = "accepted";
                    }
                    Err(err) => return ToolOutcome::err(err.message().to_owned()),
                }
            }
            ToolOutcome::ok_json(json!({
                "ok": true,
                "status": status,
                "section": bot_section.unwrap_or_default(),
                "entry": Value::Object(entry),
            }))
        }
        "remove" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(trim)
                .unwrap_or("");
            if id.is_empty() {
                return ToolOutcome::err("team_memory remove needs id.");
            }
            match app.team_memory().remove(section_ref, id, None) {
                Ok(true) => ToolOutcome::ok_json(json!({ "ok": true, "removed": id })),
                Ok(false) => ToolOutcome::err(format!("no team memory entry with id {id}")),
                Err(err) => ToolOutcome::err(err.message().to_owned()),
            }
        }
        other => ToolOutcome::err(format!(
            "unsupported team_memory action: {other} (use list, search, save, propose, or remove)"
        )),
    }
}

fn tool_skills_list(app: &App, cap: &InternalCapability, args: &Map<String, Value>) -> ToolOutcome {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(trim)
        .unwrap_or("")
        .to_lowercase();
    let store = app.store();
    let Some(bot) = store.bot(&cap.bot_id) else {
        return ToolOutcome::err("calling bot no longer exists");
    };
    let raw_skills = app.list_bot_skills(&store, bot, &cap.thread_id);
    let staged = list_staged_skill_listings(&store.data_dir, &cap.bot_id);
    let mut skills = Vec::new();
    for item in raw_skills {
        let name = get_str(&item, "name").unwrap_or("").to_owned();
        let slug = get_str(&item, "slug").unwrap_or(&name).to_owned();
        let description = get_str(&item, "description").unwrap_or("").to_owned();
        let enabled = get(&item, "enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let origin = get_str(&item, "origin").unwrap_or("bot").to_owned();
        let skill_path = get_str(&item, "file")
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let ws = workspace_dir(&store.data_dir, &cap.bot_id);
                let managed = ws.join("skills").join(&slug).join("SKILL.md");
                if managed.exists() {
                    managed.to_string_lossy().into_owned()
                } else {
                    ws.join(".claude")
                        .join("skills")
                        .join(&slug)
                        .join("SKILL.md")
                        .to_string_lossy()
                        .into_owned()
                }
            });
        if !query.is_empty() {
            if !enabled {
                continue;
            }
            if !name.to_lowercase().contains(&query) && !description.to_lowercase().contains(&query)
            {
                continue;
            }
        }
        skills.push(json!({
            "name": name,
            "slug": slug,
            "description": description,
            "enabled": enabled,
            "origin": origin,
            "path": skill_path,
        }));
    }
    ToolOutcome::ok_json(json!({
        "botId": cap.bot_id,
        "skills": skills,
        "staged": staged,
    }))
}

fn notification_belongs_to_bot(n: &Value, bot_id: &str, bot_threads: &HashSet<String>) -> bool {
    let Some(map) = n.as_object() else {
        return false;
    };
    if let Some(bid) = map.get("botId").and_then(Value::as_str) {
        return bid == bot_id;
    }
    if let Some(tid) = map.get("threadId").and_then(Value::as_str) {
        return bot_threads.contains(tid);
    }
    false
}

fn bot_thread_set(bot: &Obj) -> HashSet<String> {
    let mut set = HashSet::new();
    if let Some(main_tid) = get_str(bot, "threadId") {
        set.insert(main_tid.to_owned());
    }
    if let Some(tasks) = bot.get("tasks").and_then(Value::as_array) {
        for task in tasks.iter().filter_map(Value::as_object) {
            if let Some(tid) = get_str(task, "threadId") {
                set.insert(tid.to_owned());
            }
        }
    }
    set
}

fn tool_notifications_list(
    app: &App,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    let unread_only = args
        .get("unread_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(1, 200) as usize)
        .unwrap_or(50);
    let store = app.store();
    let Some(bot) = store.bot(&cap.bot_id) else {
        return ToolOutcome::err("calling bot no longer exists");
    };
    let threads = bot_thread_set(bot);
    let recent = match store.recent_notifications() {
        Ok(items) => items,
        Err(err) => return ToolOutcome::err(format!("failed to read notifications: {err}")),
    };
    let filtered: Vec<Value> = recent
        .into_iter()
        .filter(|n| notification_belongs_to_bot(n, &cap.bot_id, &threads))
        .filter(|n| !unread_only || !truthy(n.get("read")))
        .take(limit)
        .collect();
    let total = filtered.len();
    ToolOutcome::ok_json(json!({
        "botId": cap.bot_id,
        "notifications": filtered,
        "total": total,
    }))
}

fn tool_notifications_read(
    app: &App,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty());
    let mark_all = args
        .get("all")
        .and_then(Value::as_bool)
        .unwrap_or(id.is_none());

    let mut store = app.store();
    let Some(bot) = store.bot(&cap.bot_id).cloned() else {
        return ToolOutcome::err("calling bot no longer exists");
    };
    let threads = bot_thread_set(&bot);
    let recent = match store.recent_notifications() {
        Ok(items) => items,
        Err(err) => return ToolOutcome::err(format!("failed to read notifications: {err}")),
    };

    if let Some(target_id) = id {
        let owned = recent.iter().any(|n| {
            n.get("id").and_then(Value::as_str) == Some(target_id)
                && notification_belongs_to_bot(n, &cap.bot_id, &threads)
        });
        if !owned {
            return ToolOutcome::err(format!("no such notification for this bot: {target_id}"));
        }
        return match store.read_notification(target_id) {
            Ok(true) => ToolOutcome::ok_json(json!({ "ok": true, "read": target_id })),
            Ok(false) => ToolOutcome::err(format!("no such notification: {target_id}")),
            Err(err) => ToolOutcome::err(err),
        };
    }

    if mark_all {
        let mut marked = 0usize;
        for n in recent {
            if !notification_belongs_to_bot(&n, &cap.bot_id, &threads) {
                continue;
            }
            if truthy(n.get("read")) {
                continue;
            }
            if let Some(nid) = n.get("id").and_then(Value::as_str)
                && store.read_notification(nid).unwrap_or(false)
            {
                marked += 1;
            }
        }
        return ToolOutcome::ok_json(json!({ "ok": true, "marked": marked }));
    }

    ToolOutcome::err("notifications_read needs id or all: true")
}

fn bot_usage_totals(
    data_dir: &Path,
    bot_id: &str,
    thread_filter: Option<&str>,
    now: i64,
) -> (f64, u64, f64, u64) {
    let file = usage_file_for(data_dir, now);
    let Ok(text) = fs::read_to_string(&file) else {
        return (0.0, 0, 0.0, 0);
    };
    let month = month_key(now);
    let day = day_key(now);
    let (mut day_usd, mut day_tokens, mut month_usd, mut month_tokens) = (0.0, 0u64, 0.0, 0u64);
    for line in text.lines().filter(|l| !l.is_empty()) {
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if map.get("botId").and_then(Value::as_str) != Some(bot_id) {
            continue;
        }
        if let Some(tid) = thread_filter
            && map.get("threadId").and_then(Value::as_str) != Some(tid)
        {
            continue;
        }
        let at = map.get("at").and_then(Value::as_str).unwrap_or("");
        if !at.starts_with(&month) {
            continue;
        }
        let usd = map
            .get("costUsd")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0);
        let tok = |k: &str| map.get(k).and_then(Value::as_u64).unwrap_or(0);
        let tokens = tok("input")
            .saturating_add(tok("output"))
            .saturating_add(tok("cachedInput"));
        month_usd += usd;
        month_tokens = month_tokens.saturating_add(tokens);
        if at.starts_with(&day) {
            day_usd += usd;
            day_tokens = day_tokens.saturating_add(tokens);
        }
    }
    (day_usd, day_tokens, month_usd, month_tokens)
}

fn caps_json(limits: &UsageCapLimits) -> Value {
    json!({
        "dailyUsd": limits.daily_usd,
        "monthlyUsd": limits.monthly_usd,
        "dailyTokens": limits.daily_tokens,
        "monthlyTokens": limits.monthly_tokens,
    })
}

fn tool_usage_limits(
    app: &App,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    if let Err(refusal) = usage_limits_request(args) {
        return ToolOutcome::err(refusal.text);
    }
    let scope = args
        .get("scope")
        .and_then(Value::as_str)
        .map(|s| trim(s).to_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "subscription".to_owned());
    let period = args
        .get("period")
        .and_then(Value::as_str)
        .map(|s| trim(s).to_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "today".to_owned());
    let this_thread = args
        .get("thread")
        .and_then(Value::as_str)
        .is_some_and(|s| trim(s).eq_ignore_ascii_case("this"));

    let now = now_ms();
    let cfg = app.live_config_json();
    let env = app.config_env_snapshot();
    let (stops, server_caps) = effective_server_caps(&cfg, &env);
    let server_totals = server_usage_totals(app.data_dir(), now);
    let thread_filter = this_thread.then_some(cap.thread_id.as_str());
    let (bot_day_usd, bot_day_tokens, bot_month_usd, bot_month_tokens) =
        bot_usage_totals(app.data_dir(), &cap.bot_id, thread_filter, now);
    let bot_caps = cfg
        .pointer(&format!("/usageCaps/bots/{}", cap.bot_id))
        .cloned()
        .unwrap_or(Value::Null);
    let stops_str = match stops {
        CapStops::Unattended => "unattended",
        CapStops::Everything => "everything",
    };

    ToolOutcome::ok_json(json!({
        "scope": scope,
        "period": period,
        "botId": cap.bot_id,
        "threadId": thread_filter,
        "stops": stops_str,
        "utcDay": day_key(now),
        "utcMonth": month_key(now),
        "serverCaps": caps_json(&server_caps),
        "botCaps": bot_caps,
        "serverTotals": {
            "day": { "usd": server_totals.day.usd, "tokens": server_totals.day.tokens },
            "month": { "usd": server_totals.month.usd, "tokens": server_totals.month.tokens },
        },
        "botTotals": {
            "day": { "usd": bot_day_usd, "tokens": bot_day_tokens },
            "month": { "usd": bot_month_usd, "tokens": bot_month_tokens },
        },
    }))
}

fn tool_trigger_info(
    app: &App,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("list");
    let trigger_id = args
        .get("trigger_id")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty());

    let mut routines = app.list_routines_for_bot(&cap.bot_id);
    let mut webhooks: Vec<Value> = {
        let mgr = app
            .webhooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mgr.list()
            .into_iter()
            .filter(|w| get_str(w, "botId") == Some(cap.bot_id.as_str()))
            .map(|mut w| {
                // Never expose webhook secrets over MCP.
                w.shift_remove("secret");
                w.shift_remove("secretHash");
                Value::Object(w)
            })
            .collect()
    };
    let mut app_triggers: Vec<Value> = {
        let triggers = app
            .app_triggers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        triggers
            .list()
            .into_iter()
            .filter(|t| get_str(t, "botId") == Some(cap.bot_id.as_str()))
            .map(Value::Object)
            .collect()
    };
    if let Some(tid) = trigger_id {
        routines.retain(|r| r.get("id").and_then(Value::as_str) == Some(tid));
        webhooks.retain(|w| w.get("id").and_then(Value::as_str) == Some(tid));
        app_triggers.retain(|t| t.get("id").and_then(Value::as_str) == Some(tid));
    }
    let now = now_ms();
    ToolOutcome::ok_json(json!({
        "action": action,
        "botId": cap.bot_id,
        "now": iso(now),
        "timeZone": app.time_zone.iana_name().unwrap_or("UTC"),
        "routines": routines,
        "webhooks": webhooks,
        "appTriggers": app_triggers,
    }))
}

fn tool_what_changed(
    app: &App,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    // Inline text comparison mode if both texts are provided.
    if let (Some(orig), Some(edited)) = (
        args.get("original_text").and_then(Value::as_str),
        args.get("edited_text").and_then(Value::as_str),
    ) {
        let diff = crate::memory_journal::unified_diff(orig, edited, "text", 8_000);
        return ToolOutcome::ok_json(json!({
            "mode": "diff",
            "added": diff.added,
            "removed": diff.removed,
            "truncated": diff.truncated,
            "diff": diff.text,
        }));
    }

    let target_thread = args
        .get("thread_id")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cap.thread_id);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(1, 100) as usize)
        .unwrap_or(20);
    let since_ms = args.get("since_ms").and_then(Value::as_i64);

    let mut store = app.store();
    if store.task_by_thread(&cap.bot_id, target_thread).is_none() {
        return ToolOutcome::err("target thread does not belong to this bot");
    }
    let rows = match store.active_path(target_thread) {
        Ok(rows) => rows,
        Err(err) => return ToolOutcome::err(format!("failed to read thread messages: {err}")),
    };
    let filtered: Vec<&Obj> = rows
        .iter()
        .filter(|m| since_ms.is_none_or(|since| get_i64(m, "at").unwrap_or(0) >= since))
        .collect();
    let start = filtered.len().saturating_sub(limit);
    let mut messages = Vec::new();
    let mut digests = Vec::new();
    for m in &filtered[start..] {
        let id = get_str(m, "id").unwrap_or("");
        let role = get_str(m, "role").unwrap_or("");
        let kind = get_str(m, "kind").unwrap_or("text");
        let at = get_i64(m, "at").unwrap_or(0);
        let text = get_str(m, "text")
            .map(|t| {
                let redacted = redact_secrets_in_text(t);
                crate::js::slice_utf16(&redacted, 0, 300)
            })
            .unwrap_or_default();
        messages.push(json!({
            "id": id,
            "role": role,
            "kind": kind,
            "at": at,
            "preview": text,
        }));
        if let Some(digest) = m.get("digest") {
            digests.push(json!({
                "messageId": id,
                "at": at,
                "digest": digest,
            }));
        }
    }
    ToolOutcome::ok_json(json!({
        "threadId": target_thread,
        "messageCount": messages.len(),
        "messages": messages,
        "digests": digests,
    }))
}

fn tool_create_options_card(
    app: &App,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    let Some(raw_title) = args.get("title").and_then(Value::as_str) else {
        return ToolOutcome::err("title must be a string.");
    };
    let title = trim(&redact_secrets_in_text(raw_title)).to_owned();
    if title.is_empty() {
        return ToolOutcome::err("title must not be blank.");
    }
    if utf16_len(&title) > 120 {
        return ToolOutcome::err("title must be at most 120 characters.");
    }
    let subtitle = match args.get("subtitle") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(raw)) => {
            let s = trim(&redact_secrets_in_text(raw)).to_owned();
            if utf16_len(&s) > 1_000 {
                return ToolOutcome::err("subtitle must be at most 1000 characters.");
            }
            s
        }
        Some(_) => return ToolOutcome::err("subtitle must be a string."),
    };
    let Some(raw_options) = args.get("options").and_then(Value::as_array) else {
        return ToolOutcome::err("options must be an array of strings.");
    };
    if raw_options.len() < 2 || raw_options.len() > 6 {
        return ToolOutcome::err("options must contain 2-6 items.");
    }
    let mut options = Vec::with_capacity(raw_options.len());
    let mut seen = HashSet::new();
    for (idx, item) in raw_options.iter().enumerate() {
        let Some(raw_opt) = item.as_str() else {
            return ToolOutcome::err(format!("options[{idx}] must be a string."));
        };
        let opt = trim(&redact_secrets_in_text(raw_opt)).to_owned();
        if opt.is_empty() {
            return ToolOutcome::err(format!("options[{idx}] must not be blank."));
        }
        if utf16_len(&opt) > 120 {
            return ToolOutcome::err(format!("options[{idx}] must be at most 120 characters."));
        }
        if !seen.insert(opt.clone()) {
            return ToolOutcome::err(format!("options must be unique; \"{opt}\" is repeated."));
        }
        options.push(opt);
    }

    let mut store = app.store();
    let Some(bot) = store.bot(&cap.bot_id).cloned() else {
        return ToolOutcome::err("calling bot no longer exists");
    };
    if store.task_by_thread(&cap.bot_id, &cap.thread_id).is_none() {
        return ToolOutcome::err("source conversation does not belong to sender");
    }
    let bot_name = get_str(&bot, "name").unwrap_or("").to_owned();
    let bot_color = get_str(&bot, "color").unwrap_or("green").to_owned();
    let card = json!({
        "title": title,
        "subtitle": subtitle,
        "options": options,
    });
    let message = obj(json!({
        "role": "bot",
        "kind": "options",
        "from": {
            "botId": cap.bot_id,
            "name": bot_name,
            "color": bot_color,
        },
        "card": card,
    }));
    match store.append_message(&cap.thread_id, message) {
        Ok(appended) => {
            let message_id = get_str(&appended, "id").unwrap_or("").to_owned();
            ToolOutcome::ok_json(json!({
                "ok": true,
                "messageId": message_id,
                "threadId": cap.thread_id,
                "card": appended.get("card").cloned().unwrap_or(Value::Null),
            }))
        }
        Err(err) => ToolOutcome::err(format!("failed to append options card: {err}")),
    }
}

fn tool_post_to_thread(
    app: &App,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    let target_thread = args
        .get("thread_id")
        .and_then(Value::as_str)
        .map(trim)
        .unwrap_or("");
    let raw_message = args
        .get("message")
        .and_then(Value::as_str)
        .map(trim)
        .unwrap_or("");
    if target_thread.is_empty() || raw_message.is_empty() {
        return ToolOutcome::err("post_to_thread needs thread_id (from list_threads) and message.");
    }
    if utf16_len(raw_message) > 8_000 {
        return ToolOutcome::err("message must be at most 8000 characters.");
    }
    let delivery_id = args
        .get("delivery_id")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty());
    let redacted = redact_secrets_in_text(raw_message);

    let mut store = app.store();
    let Some(from_bot) = store.bot(&cap.bot_id).cloned() else {
        return ToolOutcome::err("calling bot no longer exists");
    };
    let Some(target_bot) = store.bot_by_thread(target_thread).cloned() else {
        return ToolOutcome::err(format!("no such thread: {target_thread}"));
    };
    let target_bot_id = get_str(&target_bot, "id").unwrap_or("");
    let target_bot_name = get_str(&target_bot, "name").unwrap_or("").to_owned();
    if target_bot_id != cap.bot_id && !can_reach(&from_bot, &target_bot) {
        let why = reach_refusal(&from_bot, &target_bot, None)
            .unwrap_or_else(|| "target thread cannot be reached".to_owned());
        return ToolOutcome::err(why);
    }

    if let Some(did) = delivery_id
        && let Ok(existing) = store.messages_for(target_thread)
        && existing
            .iter()
            .any(|m| get_str(m, "deliveryId") == Some(did))
    {
        return ToolOutcome::ok_json(json!({
            "ok": true,
            "duplicate": true,
            "threadId": target_thread,
            "botName": target_bot_name,
            "deliveryId": did,
        }));
    }

    let from_name = get_str(&from_bot, "name").unwrap_or("").to_owned();
    let from_color = get_str(&from_bot, "color").unwrap_or("green").to_owned();
    let mut msg = obj(json!({
        "role": "bot",
        "kind": "text",
        "text": redacted,
        "from": {
            "botId": cap.bot_id,
            "name": from_name,
            "color": from_color,
        },
        "peerNote": true,
    }));
    if let Some(did) = delivery_id {
        msg.insert("deliveryId".into(), json!(did));
    }
    match store.append_message(target_thread, msg) {
        Ok(appended) => ToolOutcome::ok_json(json!({
            "ok": true,
            "duplicate": false,
            "threadId": target_thread,
            "botName": target_bot_name,
            "messageId": get_str(&appended, "id").unwrap_or(""),
            "deliveryId": delivery_id,
        })),
        Err(err) => ToolOutcome::err(format!("failed to post to thread: {err}")),
    }
}

fn resolve_target_bot<'a>(bots: &'a [Obj], query: &str) -> Option<&'a Obj> {
    let q = trim(query);
    if q.is_empty() {
        return None;
    }
    if let Some(exact) = bots.iter().find(|b| get_str(b, "id") == Some(q)) {
        return Some(exact);
    }
    if q.len() >= 8 {
        let prefix_matches: Vec<&Obj> = bots
            .iter()
            .filter(|b| get_str(b, "id").is_some_and(|id| id.starts_with(q)))
            .collect();
        if prefix_matches.len() == 1 {
            return Some(prefix_matches[0]);
        }
    }
    let lower = q.to_lowercase();
    let stripped = lower.strip_prefix('@').unwrap_or(&lower);
    let name_matches: Vec<&Obj> = bots
        .iter()
        .filter(|b| get_str(b, "name").is_some_and(|n| n.to_lowercase() == stripped))
        .collect();
    if name_matches.len() == 1 {
        return Some(name_matches[0]);
    }
    None
}

fn tool_coordinate_bots(
    app: &Arc<App>,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    if cap.depth >= MAX_COORDINATION_DEPTH {
        return ToolOutcome::err("maximum coordination depth reached; cannot dispatch further.");
    }
    let raw_message = args
        .get("message")
        .and_then(Value::as_str)
        .map(trim)
        .unwrap_or("");
    if raw_message.is_empty() {
        return ToolOutcome::err("coordinate_bots needs message.");
    }
    if utf16_len(raw_message) > 12_000 {
        return ToolOutcome::err("coordinate_bots message must be at most 12000 characters.");
    }
    let mut raw_ids: Vec<String> = Vec::new();
    if let Some(arr) = args.get("bot_ids").and_then(Value::as_array) {
        for item in arr {
            let Some(s) = item.as_str().map(trim).filter(|s| !s.is_empty()) else {
                return ToolOutcome::err(
                    "coordinate_bots bot_ids entries must be non-empty strings.",
                );
            };
            raw_ids.push(s.to_owned());
        }
    } else if let Some(single) = args
        .get("bot_id")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
    {
        raw_ids.push(single.to_owned());
    }
    if raw_ids.is_empty() || raw_ids.len() > 4 {
        return ToolOutcome::err(
            "coordinate_bots needs bot_ids with 1-4 teammate ids (from list_bots).",
        );
    }
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(redact_secrets_in_text);
    let thread_mode = args
        .get("thread")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("standing");
    let new_title = args
        .get("title")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(redact_secrets_in_text);

    let mut store = app.store();
    let Some(from_bot) = store.bot(&cap.bot_id).cloned() else {
        return ToolOutcome::err("calling bot no longer exists");
    };
    let from_name = get_str(&from_bot, "name").unwrap_or("").to_owned();

    // Validate every target BEFORE starting any turn (prevents partial dispatches on invalid input).
    let mut targets: Vec<Obj> = Vec::with_capacity(raw_ids.len());
    let mut seen_ids: HashSet<String> = HashSet::new();
    for query in &raw_ids {
        let Some(target) = resolve_target_bot(&store.bots, query).cloned() else {
            return ToolOutcome::err(format!("unknown teammate bot: {query}"));
        };
        let target_id = get_str(&target, "id").unwrap_or("").to_owned();
        if target_id == cap.bot_id {
            return ToolOutcome::err("cannot coordinate with yourself; self-loop is not allowed.");
        }
        if !can_reach(&from_bot, &target) {
            let why = reach_refusal(&from_bot, &target, None)
                .unwrap_or_else(|| format!("cannot reach bot {target_id}"));
            return ToolOutcome::err(why);
        }
        if seen_ids.insert(target_id) {
            targets.push(target);
        }
    }

    let message_text = redact_secrets_in_text(raw_message);
    let mut receipts = Vec::with_capacity(targets.len());
    let mut any_ok = false;

    for target in targets {
        let target_id = get_str(&target, "id").unwrap_or("").to_owned();
        let target_name = get_str(&target, "name").unwrap_or("").to_owned();
        let target_thread = if thread_mode == "new" {
            let opened_by = json!({
                "botId": cap.bot_id,
                "botName": from_name,
                "threadId": cap.thread_id,
            });
            match store.create_task(&target_id, new_title.as_deref(), false, Some(&opened_by)) {
                Ok(Some(task)) => get_str(&task, "threadId").unwrap_or("").to_owned(),
                Ok(None) => {
                    receipts.push(json!({
                        "botId": target_id,
                        "botName": target_name,
                        "ok": false,
                        "error": "could not create thread on target bot",
                    }));
                    continue;
                }
                Err(err) => {
                    receipts.push(json!({
                        "botId": target_id,
                        "botName": target_name,
                        "ok": false,
                        "error": err,
                    }));
                    continue;
                }
            }
        } else if thread_mode == "standing" {
            get_str(&target, "threadId").unwrap_or("").to_owned()
        } else if store.task_by_thread(&target_id, thread_mode).is_some() {
            thread_mode.to_owned()
        } else {
            receipts.push(json!({
                "botId": target_id,
                "botName": target_name,
                "ok": false,
                "error": format!("target thread {thread_mode} does not belong to {target_name}"),
            }));
            continue;
        };

        let mut peer_ask = obj(json!({
            "fromBotId": cap.bot_id,
            "fromBotName": from_name,
            "fromThreadId": cap.thread_id,
        }));
        if let Some(r) = &reason {
            peer_ask.insert("reason".into(), json!(r));
        }
        let send = DirectSend {
            bot_id: target_id.clone(),
            thread_id: target_thread.clone(),
            text: message_text.clone(),
            send_id: None,
            reply_to_id: None,
            peer_ask: Some(Value::Object(peer_ask)),
            sender: None,
            unattended: true,
            follow_up: None,
            is_person: false,
        };
        match start_turn(app, &mut store, &send) {
            Ok(msg) => {
                any_ok = true;
                receipts.push(json!({
                    "botId": target_id,
                    "botName": target_name,
                    "threadId": target_thread,
                    "messageId": get_str(&msg, "id").unwrap_or(""),
                    "ok": true,
                    "status": "started",
                }));
            }
            Err(err) => {
                receipts.push(json!({
                    "botId": target_id,
                    "botName": target_name,
                    "threadId": target_thread,
                    "ok": false,
                    "error": err.message,
                }));
            }
        }
    }

    if !any_ok {
        return ToolOutcome {
            text: stringify_raw(&json!({ "ok": false, "receipts": receipts })),
            is_error: true,
        };
    }
    ToolOutcome::ok_json(json!({ "ok": true, "receipts": receipts }))
}

// ---------------------------------------------------------------------------
// `data` server tools
// ---------------------------------------------------------------------------

fn tool_data_tables(app: &App, cap: &InternalCapability) -> ToolOutcome {
    let sheet = app.data_sheets().snapshot(app.data_dir(), &cap.bot_id);
    let tables: Vec<Value> = sheet
        .get("sources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|src| {
            let cols = src
                .get("columns")
                .and_then(Value::as_array)
                .map(|c| c.len())
                .unwrap_or(0);
            json!({
                "name": src.get("name").cloned().unwrap_or(Value::Null),
                "kind": src.get("kind").cloned().unwrap_or(Value::Null),
                "rowCount": src.get("rowCount").cloned().unwrap_or(json!(0)),
                "columnCount": cols,
                "loadedAt": src.get("loadedAt").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let cards: Vec<Value> = sheet
        .get("cards")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|card| {
            json!({
                "id": card.get("id").cloned().unwrap_or(Value::Null),
                "kind": card.get("kind").cloned().unwrap_or(Value::Null),
                "title": card.get("title").cloned().unwrap_or(Value::Null),
                "status": card.get("status").cloned().unwrap_or(Value::Null),
                "rowCount": card.get("rowCount").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    ToolOutcome::ok_json(json!({
        "botId": cap.bot_id,
        "tables": tables,
        "cards": cards,
        "updatedAt": sheet.get("updatedAt").cloned().unwrap_or(Value::Null),
    }))
}

fn tool_data_describe(
    app: &App,
    cap: &InternalCapability,
    args: &Map<String, Value>,
) -> ToolOutcome {
    let sheet = app.data_sheets().snapshot(app.data_dir(), &cap.bot_id);
    let sources = sheet
        .get("sources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let cards = sheet
        .get("cards")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let id = args
        .get("id")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty());
    let target = args
        .get("table")
        .or_else(|| args.get("target"))
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty());

    if id.is_some() && target.is_some() {
        return ToolOutcome::err("Pass either table/target or id, not both.");
    }

    if let Some(card_id) = id {
        let Some(card) = cards
            .iter()
            .find(|c| c.get("id").and_then(Value::as_str) == Some(card_id))
        else {
            return ToolOutcome::err(format!("Card not found: {card_id}"));
        };
        return ToolOutcome::ok_json(json!({
            "card": card,
        }));
    }

    if let Some(table_name) = target {
        if let Some(src) = sources
            .iter()
            .find(|s| s.get("name").and_then(Value::as_str) == Some(table_name))
        {
            let columns = src
                .get("columns")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let row_count = src
                .get("rowCount")
                .and_then(Value::as_u64)
                .or_else(|| {
                    src.get("rows")
                        .and_then(Value::as_array)
                        .map(|r| r.len() as u64)
                })
                .unwrap_or(0);
            return ToolOutcome::ok_json(json!({
                "table": table_name,
                "kind": src.get("kind").cloned().unwrap_or(Value::Null),
                "rowCount": row_count,
                "columns": columns,
                "loadedAt": src.get("loadedAt").cloned().unwrap_or(Value::Null),
            }));
        }
        let available: Vec<&str> = sources
            .iter()
            .filter_map(|s| s.get("name").and_then(Value::as_str))
            .collect();
        return ToolOutcome::err(format!(
            "Table not found: {table_name}. Available tables: {}",
            if available.is_empty() {
                "(none)".to_owned()
            } else {
                available.join(", ")
            }
        ));
    }

    // No arguments: return latest card (if any) + table/card catalog.
    let latest_card = cards.last().cloned();
    let table_names: Vec<&str> = sources
        .iter()
        .filter_map(|s| s.get("name").and_then(Value::as_str))
        .collect();
    ToolOutcome::ok_json(json!({
        "botId": cap.bot_id,
        "latestCard": latest_card,
        "tables": table_names,
        "cardCount": cards.len(),
    }))
}

fn validate_read_only_sql(sql: &str) -> Result<String, String> {
    let trimmed = trim(sql).trim_end_matches(';').trim();
    if trimmed.is_empty() {
        return Err("SQL statement is empty.".to_owned());
    }
    // Reject multiple statements separated by `;` outside single-quoted strings.
    let mut in_quote = false;
    for ch in trimmed.chars() {
        if ch == '\'' {
            in_quote = !in_quote;
        } else if ch == ';' && !in_quote {
            return Err("Only a single read-only statement is allowed.".to_owned());
        }
    }
    let upper = trimmed.to_ascii_uppercase();
    let first_word = upper.split_whitespace().next().unwrap_or("");
    if !matches!(first_word, "SELECT" | "SHOW" | "DESCRIBE" | "WITH") {
        return Err(format!(
            "{first_word} is not allowed here. Only read-only queries (SELECT, SHOW, DESCRIBE) are permitted."
        ));
    }
    // Reject mutating keywords anywhere outside string literals.
    let stripped = strip_sql_string_literals(&upper);
    for forbidden in [
        "INSERT", "UPDATE", "DELETE", "DROP", "ALTER", "CREATE", "TRUNCATE", "ATTACH", "DETACH",
        "COPY", "EXPORT", "IMPORT", "PRAGMA", "REPLACE", "MERGE", "INSTALL", "LOAD", "CALL",
    ] {
        if sql_contains_word(&stripped, forbidden) {
            return Err(format!(
                "{forbidden} is not allowed here. Only read-only queries are permitted."
            ));
        }
    }
    Ok(trimmed.to_owned())
}

fn strip_sql_string_literals(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut in_quote = false;
    for ch in sql.chars() {
        if ch == '\'' {
            in_quote = !in_quote;
            out.push(' ');
        } else if !in_quote {
            out.push(ch);
        }
    }
    out
}

fn sql_contains_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|token| token == word)
}

fn safe_bot_source_path(data_dir: &Path, bot_id: &str, raw_path: &str) -> Option<PathBuf> {
    let candidate = Path::new(raw_path);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace_dir(data_dir, bot_id).join(candidate)
    };
    let real = fs::canonicalize(&resolved).ok()?;
    let allowed_roots = [
        fs::canonicalize(workspace_dir(data_dir, bot_id)).ok(),
        fs::canonicalize(data_dir.join("bots").join(bot_id)).ok(),
    ];
    if !allowed_roots
        .iter()
        .flatten()
        .any(|root| real == *root || real.starts_with(root))
    {
        return None;
    }
    let meta = fs::metadata(&real).ok()?;
    if !meta.is_file() || meta.len() > MAX_DATA_FILE_BYTES {
        return None;
    }
    Some(real)
}

fn parse_csv_line(line: &str, delim: char) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' && current.is_empty() {
            in_quotes = true;
        } else if ch == delim {
            fields.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    fields.push(current);
    fields
}

fn load_source_rows(
    data_dir: &Path,
    bot_id: &str,
    src: &Map<String, Value>,
) -> (Vec<Map<String, Value>>, &'static str) {
    let col_names: Vec<String> = src
        .get("columns")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();

    if let Some(arr) = src.get("rows").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for row in arr {
            match row {
                Value::Object(m) => out.push(m.clone()),
                Value::Array(cells) => {
                    let mut m = Map::new();
                    for (i, cell) in cells.iter().enumerate() {
                        let key = col_names
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| format!("col_{i}"));
                        m.insert(key, cell.clone());
                    }
                    out.push(m);
                }
                _ => {}
            }
        }
        return (out, "rows");
    }

    if let Some(raw_path) = src.get("source").and_then(Value::as_str)
        && let Some(path) = safe_bot_source_path(data_dir, bot_id, raw_path)
        && let Ok(text) = fs::read_to_string(&path)
    {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "json"
            && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text)
        {
            let rows: Vec<Map<String, Value>> = items
                .into_iter()
                .filter_map(|v| v.as_object().cloned())
                .collect();
            return (rows, "file");
        }
        if matches!(ext.as_str(), "ndjson" | "jsonl") {
            let rows: Vec<Map<String, Value>> = text
                .lines()
                .filter(|l| !l.trim().is_empty())
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .filter_map(|v| v.as_object().cloned())
                .collect();
            return (rows, "file");
        }
        if matches!(ext.as_str(), "csv" | "tsv") {
            let delim = if ext == "tsv" { '\t' } else { ',' };
            let mut lines = text.lines().filter(|l| !l.trim().is_empty());
            if let Some(header_line) = lines.next() {
                let headers = parse_csv_line(header_line, delim);
                let mut rows = Vec::new();
                for line in lines {
                    let cells = parse_csv_line(line, delim);
                    let mut m = Map::new();
                    for (idx, header) in headers.iter().enumerate() {
                        let val = cells.get(idx).cloned().unwrap_or_default();
                        m.insert(header.clone(), Value::String(val));
                    }
                    rows.push(m);
                }
                return (rows, "file");
            }
        }
    }

    (Vec::new(), "metadata-only")
}

fn row_matches_filter(row: &Map<String, Value>, filter: &Map<String, Value>) -> bool {
    for (col, expected) in filter {
        let Some(actual) = row.get(col) else {
            return false;
        };
        if let Some(spec) = expected.as_object()
            && let Some(substr) = spec.get("contains").and_then(Value::as_str)
        {
            let text = match actual {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            if !text.to_lowercase().contains(&substr.to_lowercase()) {
                return false;
            }
            continue;
        }
        let matched = match (actual, expected) {
            (Value::String(a), Value::String(b)) => a.eq_ignore_ascii_case(b),
            (a, b) => a == b,
        };
        if !matched {
            return false;
        }
    }
    true
}

struct ParsedSimpleSelect {
    table: String,
    columns: Option<Vec<String>>,
    filter: Map<String, Value>,
    limit: Option<usize>,
    offset: Option<usize>,
}

fn parse_simple_select(sql: &str) -> Option<ParsedSimpleSelect> {
    let trimmed = sql.trim();
    let upper = trimmed.to_ascii_uppercase();
    if !upper.starts_with("SELECT ") {
        return None;
    }
    let from_idx = upper.find(" FROM ")?;
    let cols_raw = trimmed[7..from_idx].trim();
    let columns = if cols_raw == "*" {
        None
    } else {
        let list: Vec<String> = cols_raw
            .split(',')
            .map(|c| c.trim().trim_matches('"').to_owned())
            .filter(|c| !c.is_empty())
            .collect();
        if list.is_empty() { None } else { Some(list) }
    };
    let rest = trimmed[from_idx + 6..].trim();
    let rest_upper = rest.to_ascii_uppercase();

    // Reject unsupported clauses so we never approximate complex SQL.
    for complex in [" JOIN ", " GROUP BY ", " HAVING ", " UNION ", " ORDER BY "] {
        if rest_upper.contains(complex) {
            return None;
        }
    }

    let table_end = rest_upper
        .find(" WHERE ")
        .or_else(|| rest_upper.find(" LIMIT "))
        .or_else(|| rest_upper.find(" OFFSET "))
        .unwrap_or(rest.len());
    let table = rest[..table_end].trim().trim_matches('"').to_owned();
    if table.is_empty() || table.contains(' ') {
        return None;
    }

    let mut filter = Map::new();
    let mut limit = None;
    let mut offset = None;

    if let Some(where_pos) = rest_upper.find(" WHERE ") {
        let after_where = &rest[where_pos + 7..];
        let after_upper = after_where.to_ascii_uppercase();
        let where_end = after_upper
            .find(" LIMIT ")
            .or_else(|| after_upper.find(" OFFSET "))
            .unwrap_or(after_where.len());
        let cond_str = after_where[..where_end].trim();
        for clause in cond_str.split(" AND ").flat_map(|s| s.split(" and ")) {
            let (lhs, rhs) = clause.split_once('=')?;
            let col = lhs.trim().trim_matches('"').to_owned();
            let raw_val = rhs.trim();
            let val = if raw_val.starts_with('\'') && raw_val.ends_with('\'') && raw_val.len() >= 2
            {
                Value::String(raw_val[1..raw_val.len() - 1].replace("''", "'"))
            } else if let Ok(i) = raw_val.parse::<i64>() {
                json!(i)
            } else if let Ok(f) = raw_val.parse::<f64>() {
                json!(f)
            } else if raw_val.eq_ignore_ascii_case("true") {
                Value::Bool(true)
            } else if raw_val.eq_ignore_ascii_case("false") {
                Value::Bool(false)
            } else {
                Value::String(raw_val.to_owned())
            };
            filter.insert(col, val);
        }
    }

    if let Some(limit_pos) = rest_upper.find(" LIMIT ") {
        let token = rest[limit_pos + 7..].split_whitespace().next()?;
        limit = token.parse::<usize>().ok();
    }
    if let Some(offset_pos) = rest_upper.find(" OFFSET ") {
        let token = rest[offset_pos + 8..].split_whitespace().next()?;
        offset = token.parse::<usize>().ok();
    }

    Some(ParsedSimpleSelect {
        table,
        columns,
        filter,
        limit,
        offset,
    })
}

fn tool_data_query(app: &App, cap: &InternalCapability, args: &Map<String, Value>) -> ToolOutcome {
    let mut table_name = args
        .get("table")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut filter = args
        .get("filter")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut columns: Option<Vec<String>> =
        args.get("columns").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    let mut limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(1, DATA_QUERY_MAX_ROWS as u64) as usize)
        .unwrap_or(DATA_QUERY_DEFAULT_ROWS);
    let mut offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;

    if let Some(raw_sql) = args
        .get("sql")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
    {
        let clean_sql = match validate_read_only_sql(raw_sql) {
            Ok(s) => s,
            Err(err) => return ToolOutcome::err(err),
        };
        let upper = clean_sql.to_ascii_uppercase();
        if upper == "SHOW TABLES" {
            return tool_data_tables(app, cap);
        }
        if let Some(target) = upper.strip_prefix("DESCRIBE ") {
            let mut desc_args = Map::new();
            let orig_target = clean_sql[9..].trim().trim_matches('"');
            let _ = target;
            desc_args.insert("table".into(), json!(orig_target));
            return tool_data_describe(app, cap, &desc_args);
        }
        let Some(parsed) = parse_simple_select(&clean_sql) else {
            return ToolOutcome::err(
                "Only simple read-only SELECT ... FROM <table> [WHERE col = val] [LIMIT n], SHOW TABLES, and DESCRIBE <table> are supported in-process; or pass table + filter.",
            );
        };
        table_name = Some(parsed.table);
        if columns.is_none() {
            columns = parsed.columns;
        }
        for (k, v) in parsed.filter {
            filter.entry(k).or_insert(v);
        }
        if let Some(sql_limit) = parsed.limit {
            limit = sql_limit.clamp(1, DATA_QUERY_MAX_ROWS);
        }
        if let Some(sql_offset) = parsed.offset {
            offset = sql_offset;
        }
    }

    let Some(table) = table_name else {
        return ToolOutcome::err("data_query needs table or sql.");
    };
    let sheet = app.data_sheets().snapshot(app.data_dir(), &cap.bot_id);
    let Some(src) = sheet
        .get("sources")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .find(|s| s.get("name").and_then(Value::as_str) == Some(table.as_str()))
        })
    else {
        return ToolOutcome::err(format!("Table not found: {table}"));
    };

    let (all_rows, backing) = load_source_rows(app.data_dir(), &cap.bot_id, src);
    let matched: Vec<&Map<String, Value>> = all_rows
        .iter()
        .filter(|row| row_matches_filter(row, &filter))
        .collect();
    let total_matched = matched.len();

    let mut out_rows: Vec<Value> = Vec::new();
    let mut byte_budget = 0usize;
    let mut truncated = total_matched > offset.saturating_add(limit);
    for row in matched.into_iter().skip(offset).take(limit) {
        let projected = if let Some(cols) = &columns {
            let mut m = Map::new();
            for c in cols {
                m.insert(c.clone(), row.get(c).cloned().unwrap_or(Value::Null));
            }
            Value::Object(m)
        } else {
            Value::Object(row.clone())
        };
        let size = stringify_raw(&projected).len();
        if byte_budget.saturating_add(size) > DATA_QUERY_MAX_BYTES && !out_rows.is_empty() {
            truncated = true;
            break;
        }
        byte_budget = byte_budget.saturating_add(size);
        out_rows.push(projected);
    }

    ToolOutcome::ok_json(json!({
        "table": table,
        "backing": backing,
        "columns": src.get("columns").cloned().unwrap_or_else(|| json!([])),
        "totalMatched": total_matched,
        "returned": out_rows.len(),
        "truncated": truncated,
        "rows": out_rows,
    }))
}

// ---------------------------------------------------------------------------
// `browser`, `computer`, `email`, `device` server tools (in-process live state)
// ---------------------------------------------------------------------------

fn tool_browser_status(app: &App, cap: &InternalCapability) -> ToolOutcome {
    let store = app.store();
    let Some(bot) = store.bot(&cap.bot_id) else {
        return ToolOutcome::err("calling bot no longer exists");
    };
    let bot_browser_enabled = get(bot, "browser").and_then(Value::as_bool) != Some(false);
    let profile = get_str(bot, "browserProfile").map(str::to_owned);
    let enabled = app.built_in_browser_enabled && bot_browser_enabled;
    ToolOutcome::ok_json(json!({
        "botId": cap.bot_id,
        "enabled": enabled,
        "builtInBrowserEnabled": app.built_in_browser_enabled,
        "botBrowserEnabled": bot_browser_enabled,
        "browserProfile": profile,
        "liveSessionActive": false,
    }))
}

fn tool_browser_evidence_list(app: &App, cap: &InternalCapability) -> ToolOutcome {
    let dir = app
        .data_dir()
        .join("threads")
        .join(&cap.thread_id)
        .join("evidence");
    let mut generations = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let gen_name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                let mut files: Vec<String> = fs::read_dir(entry.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|f| f.file_name().to_string_lossy().into_owned())
                    .collect();
                files.sort();
                generations.push(json!({
                    "generation": gen_name,
                    "files": files,
                }));
            }
        }
    }
    ToolOutcome::ok_json(json!({
        "threadId": cap.thread_id,
        "generations": generations,
    }))
}

fn tool_computer_status(app: &App, cap: &InternalCapability) -> ToolOutcome {
    let bot = {
        let store = app.store();
        store.bot(&cap.bot_id).cloned()
    };
    let Some(bot) = bot else {
        return ToolOutcome::err("calling bot no longer exists");
    };
    let destination = get_str(&bot, "computer").unwrap_or("auto").to_owned();
    let assigned = app.team_computers().for_bot(&bot).ok().flatten();
    let held_by_human = {
        let mut ctrl = app.computer_control();
        let key = assigned
            .as_ref()
            .map(|tc| crate::computers::team_computer_owner(&tc.id))
            .unwrap_or_else(|| cap.bot_id.clone());
        ctrl.snapshot(&key).held
    };
    let assigned_json = assigned.map(|tc| {
        json!({
            "id": tc.id,
            "name": tc.name,
            "section": tc.section,
            "problem": tc.problem,
        })
    });
    ToolOutcome::ok_json(json!({
        "botId": cap.bot_id,
        "destination": destination,
        "boatConfigured": app.boat_configured,
        "plainComputers": app.plain_computers,
        "teamComputer": assigned_json,
        "heldByHuman": held_by_human,
    }))
}

fn tool_computer_list(app: &App) -> ToolOutcome {
    let records = match app.team_computers().list() {
        Ok(list) => list,
        Err((_, msg)) => return ToolOutcome::err(msg),
    };
    let mut ctrl = app.computer_control();
    let items: Vec<Value> = records
        .into_iter()
        .map(|tc| {
            let owner_key = crate::computers::team_computer_owner(&tc.id);
            let snap = ctrl.snapshot(&owner_key);
            json!({
                "id": tc.id,
                "name": tc.name,
                "section": tc.section,
                "problem": tc.problem,
                "held": snap.held,
            })
        })
        .collect();
    ToolOutcome::ok_json(json!({
        "computers": items,
        "count": items.len(),
        "boatConfigured": app.boat_configured,
    }))
}

fn tool_email_status(app: &App) -> ToolOutcome {
    ToolOutcome::ok_json(app.email_status_summary())
}

fn tool_email_accounts_list(app: &App) -> ToolOutcome {
    let summary = app.email_status_summary();
    let accounts = summary
        .get("accounts")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let count = accounts.as_array().map_or(0, Vec::len);
    ToolOutcome::ok_json(json!({
        "state": summary.get("state").cloned().unwrap_or_else(|| json!("signed-out")),
        "accounts": accounts,
        "count": count,
    }))
}

fn tool_phone_list(app: &App) -> ToolOutcome {
    let phones = app.phones().list_all(now_ms());
    let online_count = phones
        .iter()
        .filter(|p| p.get("online").and_then(Value::as_bool) == Some(true))
        .count();
    let count = phones.len();
    ToolOutcome::ok_json(json!({
        "phones": phones,
        "count": count,
        "onlineCount": online_count,
    }))
}

fn tool_phone_status(app: &App, args: &Map<String, Value>) -> ToolOutcome {
    let wanted = args
        .get("phone")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty());
    let phones = app.phones().list_all(now_ms());
    if phones.is_empty() {
        return ToolOutcome::err("No paired phone is connected.");
    }
    let found = if let Some(name) = wanted {
        let lower = name.to_lowercase();
        phones.into_iter().find(|p| {
            p.get("key")
                .and_then(Value::as_str)
                .is_some_and(|k| k.eq_ignore_ascii_case(name))
                || p.pointer("/registration/name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.to_lowercase() == lower)
        })
    } else {
        phones.into_iter().next()
    };
    match found {
        Some(phone) => ToolOutcome::ok_json(json!({ "phone": phone })),
        None => ToolOutcome::err(format!("No paired phone matches {}.", wanted.unwrap_or(""))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::{Value, json};

    use crate::config::Settings;
    use crate::internal_cap::{CapabilityKind, MintInput};
    use crate::js::{Obj, get_str, now_ms, obj};
    use crate::routes::{Answer, Incoming};
    use crate::turn::{App, DirectSend, accept_direct_send};
    use crate::visibility::Viewer;

    fn temp_place(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn write_mock_cli(path: &Path, hold: bool) {
        let script = if hold {
            r#"
const fs = require("node:fs");
const readline = require("node:readline");
const argv = process.argv.slice(2);
if (argv.includes("--version")) {
  process.stdout.write("2.1.300 (Claude Code)\n");
  process.exit(0);
}
if (argv.includes("--help")) {
  process.stdout.write("  --autocompact <tokens>\n");
  process.exit(0);
}
const mcpIdx = argv.indexOf("--mcp-config");
const allowIdx = argv.indexOf("--allowedTools");
const mcpJson = mcpIdx >= 0 ? JSON.parse(fs.readFileSync(argv[mcpIdx + 1], "utf8")) : null;
const allowed = allowIdx >= 0 ? argv[allowIdx + 1] : null;
const captureFile = process.env.MOCK_CAPTURE_FILE;
const releaseFile = process.env.MOCK_RELEASE_FILE;
if (captureFile) {
  fs.writeFileSync(captureFile, JSON.stringify({
    argv,
    mcpJson,
    allowed,
    noProxy: process.env.NO_PROXY || null,
  }));
}
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  if (!line.trim()) return;
  const finish = () => {
    process.stdout.write(JSON.stringify({ type: "system", subtype: "init", session_id: "sess-mock-1" }) + "\n");
    process.stdout.write(JSON.stringify({ type: "assistant", message: { id: "msg-1", role: "assistant", content: [{ type: "text", text: "mock reply ok" }] } }) + "\n");
    process.stdout.write(JSON.stringify({ type: "result", subtype: "success", is_error: false, result: "mock reply ok", session_id: "sess-mock-1", total_cost_usd: 0.0 }) + "\n");
  };
  if (releaseFile) {
    const timer = setInterval(() => {
      if (fs.existsSync(releaseFile)) {
        clearInterval(timer);
        finish();
      }
    }, 20);
  } else {
    finish();
  }
});
"#
        } else {
            r#"
const fs = require("node:fs");
const readline = require("node:readline");
const argv = process.argv.slice(2);
if (argv.includes("--version")) {
  process.stdout.write("2.1.300 (Claude Code)\n");
  process.exit(0);
}
if (argv.includes("--help")) {
  process.stdout.write("  --autocompact <tokens>\n");
  process.exit(0);
}
const mcpIdx = argv.indexOf("--mcp-config");
const allowIdx = argv.indexOf("--allowedTools");
const mcpJson = mcpIdx >= 0 ? JSON.parse(fs.readFileSync(argv[mcpIdx + 1], "utf8")) : null;
const allowed = allowIdx >= 0 ? argv[allowIdx + 1] : null;
const captureFile = process.env.MOCK_CAPTURE_FILE;
if (captureFile) {
  fs.writeFileSync(captureFile, JSON.stringify({ argv, mcpJson, allowed, noProxy: process.env.NO_PROXY || null }));
}
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  if (!line.trim()) return;
  process.stdout.write(JSON.stringify({ type: "system", subtype: "init", session_id: "sess-mock-fast" }) + "\n");
  process.stdout.write(JSON.stringify({ type: "assistant", message: { id: "msg-fast", role: "assistant", content: [{ type: "text", text: "ok" }] } }) + "\n");
  process.stdout.write(JSON.stringify({ type: "result", subtype: "success", is_error: false, result: "ok", session_id: "sess-mock-fast", total_cost_usd: 0.0 }) + "\n");
});
"#
        };
        std::fs::write(path, script).expect("write mock cli");
    }

    async fn call_mcp(
        app: &Arc<App>,
        method: &str,
        path: &str,
        authorization: Option<String>,
        body: &str,
        body_too_large: bool,
    ) -> Answer {
        app.handle(Incoming {
            method,
            path,
            query: "",
            last_event_id: None,
            viewer: Viewer::All,
            is_admin: true,
            is_paired_session: false,
            companion: false,
            actor_key: None,
            sender: None,
            session_id: None,
            session_live: None,
            authorization,
            content_type: Some("application/json".to_owned()),
            content_length: None,
            range: None,
            computer_secret: None,
            if_none_match: None,
            companion_device: None,
            has_origin: false,
            is_same_origin: true,
            is_service: false,
            companion_device_header: None,
            body: body.as_bytes(),
            body_too_large,
        })
        .await
    }

    async fn post_rpc(app: &Arc<App>, server: &str, token: &str, payload: Value) -> (u16, Value) {
        let body = serde_json::to_string(&payload).unwrap();
        let ans = call_mcp(
            app,
            "POST",
            &format!("/api/internal/mcp-http/{server}"),
            Some(format!("Bearer {token}")),
            &body,
            false,
        )
        .await;
        match ans {
            Answer::Json(status, raw) => (status, serde_json::from_str(&raw).unwrap()),
            Answer::Empty(status, _) => (status, Value::Null),
            other => panic!(
                "unexpected answer variant for {server}: {:?}",
                std::mem::discriminant(&other)
            ),
        }
    }

    fn tool_json(rpc_reply: &Value) -> Value {
        assert_eq!(rpc_reply["jsonrpc"], json!("2.0"));
        assert!(
            rpc_reply.get("error").is_none(),
            "unexpected rpc error: {rpc_reply}"
        );
        assert_eq!(
            rpc_reply["result"]["isError"],
            json!(false),
            "unexpected tool error: {rpc_reply}"
        );
        let text = rpc_reply["result"]["content"][0]["text"]
            .as_str()
            .expect("tool content text");
        serde_json::from_str(text).expect("tool JSON text")
    }

    fn open_test_app(
        dir: &Path,
        cli: &Path,
        extra_env: HashMap<String, String>,
        port: u16,
    ) -> Arc<App> {
        let cfg = json!({
            "instances": {
                "claude": {
                    "driver": "claudeAgent",
                    "config": { "cli": cli.to_string_lossy() }
                }
            },
            "usageCaps": {
                "stops": "unattended",
                "server": { "dailyUsd": 25.0, "monthlyTokens": 500000 }
            }
        });
        std::fs::write(
            dir.join("config.json"),
            serde_json::to_string(&cfg).unwrap(),
        )
        .unwrap();
        let mut env = HashMap::from([
            ("TZ".to_owned(), "UTC".to_owned()),
            (
                "PATH".to_owned(),
                std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned()),
            ),
        ]);
        env.extend(extra_env);
        let settings = Settings::load(dir, &env).expect("load settings");
        assert_eq!(settings.unported, None, "settings should be owned");
        App::open_with_port(settings, port, None, None).expect("open app")
    }

    fn create_test_bot(store: &mut crate::store::Store, name: &str) -> Obj {
        store
            .create_bot(&obj(json!({ "name": name })), false, None)
            .expect("create test bot")
    }

    fn mint(
        app: &App,
        kind: CapabilityKind,
        bot_id: &str,
        thread_id: &str,
        gen_id: &str,
    ) -> String {
        app.internal_caps()
            .mint(MintInput::for_kind(
                kind,
                bot_id,
                thread_id,
                gen_id,
                Some("full".to_owned()),
            ))
            .expect("mint token")
    }

    #[tokio::test]
    async fn mcp_http_auth_and_transport_guards() {
        let dir = temp_place("orb-mcp-auth");
        let cli = dir.join("fake-claude-cli.ts");
        write_mock_cli(&cli, false);
        let app = open_test_app(&dir, &cli, HashMap::new(), 18081);

        let (bot_id, thread_id) = {
            let mut store = app.store();
            let bot = create_test_bot(&mut store, "Alpha");
            (
                get_str(&bot, "id").unwrap().to_owned(),
                get_str(&bot, "threadId").unwrap().to_owned(),
            )
        };
        let gen_id = app.internal_caps().begin_generation(&thread_id, None);
        let agents_tok = mint(&app, CapabilityKind::Agents, &bot_id, &thread_id, &gen_id);
        let hooks_tok = mint(&app, CapabilityKind::Hooks, &bot_id, &thread_id, &gen_id);

        // 404 unknown server
        match call_mcp(
            &app,
            "POST",
            "/api/internal/mcp-http/nope",
            None,
            "{}",
            false,
        )
        .await
        {
            Answer::Json(404, raw) => assert_eq!(raw, r#"{"error":"no such MCP server"}"#),
            _ => panic!("expected 404 for unknown server"),
        }
        // 405 non-POST
        match call_mcp(
            &app,
            "GET",
            "/api/internal/mcp-http/agents",
            None,
            "",
            false,
        )
        .await
        {
            Answer::Empty(405, Some(("allow", "POST"))) => {}
            _ => panic!("expected 405 allow: POST"),
        }
        // 401 missing or bad bearer
        for auth in [
            None,
            Some("Basic xyz".to_owned()),
            Some("Bearer ".to_owned()),
            Some("Bearer bad token".to_owned()),
            Some("Bearer deadbeefdeadbeef".to_owned()),
        ] {
            match call_mcp(
                &app,
                "POST",
                "/api/internal/mcp-http/agents",
                auth,
                "{}",
                false,
            )
            .await
            {
                Answer::Json(401, raw) => assert_eq!(raw, r#"{"error":"unauthorized"}"#),
                _ => panic!("expected 401 unauthorized"),
            }
        }
        // 403 wrong capability kind (agents token on /data, hooks token on /agents)
        match call_mcp(
            &app,
            "POST",
            "/api/internal/mcp-http/data",
            Some(format!("Bearer {agents_tok}")),
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            false,
        )
        .await
        {
            Answer::Json(403, raw) => {
                assert_eq!(
                    raw,
                    r#"{"error":"this internal capability cannot access that service"}"#
                );
            }
            _ => panic!("expected 403 wrong capability kind"),
        }
        match call_mcp(
            &app,
            "POST",
            "/api/internal/mcp-http/agents",
            Some(format!("Bearer {hooks_tok}")),
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            false,
        )
        .await
        {
            Answer::Json(403, _) => {}
            _ => panic!("expected 403 for hooks token on agents"),
        }
        // 400 invalid JSON & 413 oversized body
        match call_mcp(
            &app,
            "POST",
            "/api/internal/mcp-http/agents",
            Some(format!("Bearer {agents_tok}")),
            "{not-json",
            false,
        )
        .await
        {
            Answer::Json(400, _) => {}
            _ => panic!("expected 400 invalid JSON"),
        }
        match call_mcp(
            &app,
            "POST",
            "/api/internal/mcp-http/agents",
            Some(format!("Bearer {agents_tok}")),
            "{}",
            true,
        )
        .await
        {
            Answer::Json(413, _) => {}
            _ => panic!("expected 413 body too large"),
        }
        // JSON-RPC -32601 unknown method, -32602 unknown tool, batch + notification 202
        let (st, reply) = post_rpc(
            &app,
            "agents",
            &agents_tok,
            json!({ "jsonrpc": "2.0", "id": 7, "method": "nope/method" }),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(reply["error"]["code"], json!(-32601));

        let (st, reply) = post_rpc(
            &app,
            "agents",
            &agents_tok,
            json!({ "jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": { "name": "not_a_tool", "arguments": {} } }),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(reply["error"]["code"], json!(-32602));

        let (st, reply) = post_rpc(
            &app,
            "agents",
            &agents_tok,
            json!([
                { "jsonrpc": "2.0", "method": "notifications/initialized" },
                { "jsonrpc": "2.0", "id": "b1", "method": "ping" }
            ]),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(
            reply,
            json!([{ "jsonrpc": "2.0", "id": "b1", "result": {} }])
        );

        let (st, _) = post_rpc(
            &app,
            "agents",
            &agents_tok,
            json!([{ "jsonrpc": "2.0", "method": "notifications/initialized" }]),
        )
        .await;
        assert_eq!(st, 202);

        // Revoking the generation immediately invalidates the bearer (401).
        app.internal_caps().revoke_generation(&thread_id, &gen_id);
        match call_mcp(
            &app,
            "POST",
            "/api/internal/mcp-http/agents",
            Some(format!("Bearer {agents_tok}")),
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            false,
        )
        .await
        {
            Answer::Json(401, _) => {}
            _ => panic!("expected 401 after revocation"),
        }

        app.sessions.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mcp_http_agents_full_lifecycle_and_tools() {
        let dir = temp_place("orb-mcp-agents");
        let cli = dir.join("fake-claude-cli.ts");
        write_mock_cli(&cli, false);
        let app = open_test_app(&dir, &cli, HashMap::new(), 18082);

        let (alpha_id, alpha_thread, beta_id, beta_thread, secret_id, secret_thread) = {
            let mut store = app.store();
            let alpha = create_test_bot(&mut store, "Alpha");
            let aid = get_str(&alpha, "id").unwrap().to_owned();
            let ath = get_str(&alpha, "threadId").unwrap().to_owned();
            store
                .patch_bot(
                    &aid,
                    &obj(json!({ "section": "Engineering", "title": "Lead" })),
                )
                .unwrap();

            let beta = create_test_bot(&mut store, "Beta");
            let bid = get_str(&beta, "id").unwrap().to_owned();
            let bth = get_str(&beta, "threadId").unwrap().to_owned();
            store
                .patch_bot(&bid, &obj(json!({ "section": "Engineering" })))
                .unwrap();

            let secret = create_test_bot(&mut store, "SecretAdmin");
            let sid = get_str(&secret, "id").unwrap().to_owned();
            let sth = get_str(&secret, "threadId").unwrap().to_owned();
            store
                .patch_bot(&sid, &obj(json!({ "visibility": "admins" })))
                .unwrap();

            let hidden = create_test_bot(&mut store, "Archived");
            let hid = get_str(&hidden, "id").unwrap().to_owned();
            store
                .patch_bot(&hid, &obj(json!({ "hidden": true })))
                .unwrap();

            // Seed a notification and a thread message for Alpha.
            store.log_notification(&obj(json!({
                "kind": "done",
                "botId": aid,
                "threadId": ath,
                "title": "Build green",
                "body": "All tests passed",
            })));
            store
                .append_message(
                    &ath,
                    obj(json!({ "role": "user", "kind": "text", "text": "Check release status" })),
                )
                .unwrap();

            (aid, ath, bid, bth, sid, sth)
        };

        // Install a real skill for Alpha via `skills::install_skill`.
        crate::skills::install_skill(
            &dir,
            &alpha_id,
            "conversation",
            "---\nname: deploy-check\ndescription: Verify deployment readiness\n---\n# Deploy Check\n",
        )
        .unwrap();

        // Seed a usage ledger row for Alpha.
        crate::usage_ledger::append_usage_row(
            &dir,
            &crate::usage_ledger::UsageRowInput {
                bot_id: alpha_id.clone(),
                bot_name: "Alpha".to_owned(),
                section: Some("Engineering".to_owned()),
                thread_id: alpha_thread.clone(),
                instance_id: "claude".to_owned(),
                driver_kind: "claudeAgent".to_owned(),
                model: "claude-sonnet-5".to_owned(),
                input: 1000,
                output: 250,
                cached_input: Some(100),
                cost_usd: Some(0.12),
                trigger_bot_id: alpha_id.clone(),
                at_ms: now_ms(),
            },
        )
        .unwrap();

        // Seed a routine for Alpha.
        std::fs::write(
            dir.join("routines.json"),
            serde_json::to_string(&json!({
                "routines": [{
                    "id": "rtn-1",
                    "botId": alpha_id,
                    "name": "Morning Check",
                    "enabled": true
                }],
                "runs": []
            }))
            .unwrap(),
        )
        .unwrap();

        let gen_id = app.internal_caps().begin_generation(&alpha_thread, None);
        let tok = mint(
            &app,
            CapabilityKind::Agents,
            &alpha_id,
            &alpha_thread,
            &gen_id,
        );

        // 1. initialize (asked version + default version)
        let (st, init) = post_rpc(
            &app,
            "agents",
            &tok,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } }),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(init["result"]["protocolVersion"], json!("2025-03-26"));
        assert_eq!(
            init["result"]["serverInfo"]["name"],
            json!("openmausbot-agents")
        );
        assert_eq!(init["result"]["serverInfo"]["version"], json!("0.1.177"));

        let (_, init_default) = post_rpc(
            &app,
            "agents",
            &tok,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize" }),
        )
        .await;
        assert_eq!(
            init_default["result"]["protocolVersion"],
            json!("2024-11-05")
        );

        // 2. notifications/initialized -> 202
        let (st, _) = post_rpc(
            &app,
            "agents",
            &tok,
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await;
        assert_eq!(st, 202);

        // 3. ping
        let (st, ping) = post_rpc(
            &app,
            "agents",
            &tok,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(ping["result"], json!({}));

        // 4. tools/list
        let (_, listed) = post_rpc(
            &app,
            "agents",
            &tok,
            json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list" }),
        )
        .await;
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        for required in [
            "list_bots",
            "list_threads",
            "rename_thread",
            "memory_save",
            "memory_search",
            "memory_forget",
            "team_memory",
            "skills_list",
            "notifications_list",
            "notifications_read",
            "usage_limits",
            "trigger_info",
            "what_changed",
            "create_options_card",
            "post_to_thread",
            "coordinate_bots",
        ] {
            assert!(names.contains(&required), "missing tool {required}");
        }

        // 5. list_bots (respects visibility & hidden)
        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "list_bots", "arguments": {} } })).await;
        let bots_payload = tool_json(&r);
        let bot_names: Vec<&str> = bots_payload["bots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap())
            .collect();
        assert!(bot_names.contains(&"Alpha"));
        assert!(bot_names.contains(&"Beta"));
        assert!(!bot_names.contains(&"Archived"));
        assert!(!bot_names.contains(&"SecretAdmin"));
        let alpha_entry = bots_payload["bots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["id"] == json!(alpha_id))
            .unwrap();
        assert_eq!(alpha_entry["section"], json!("Engineering"));
        assert_eq!(alpha_entry["approvalMode"], json!("full"));
        assert_eq!(alpha_entry["busy"], json!(false));

        // 6. list_threads & rename_thread
        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": { "name": "list_threads", "arguments": {} } })).await;
        let threads_payload = tool_json(&r);
        assert_eq!(threads_payload["total"], json!(1));

        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": "rename_thread", "arguments": { "title": "Release Readiness" } } })).await;
        let renamed = tool_json(&r);
        assert_eq!(renamed["title"], json!("Release Readiness"));
        assert_eq!(
            get_str(
                app.store()
                    .task_by_thread(&alpha_id, &alpha_thread)
                    .unwrap(),
                "title"
            ),
            Some("Release Readiness")
        );

        // 7. memory_save + memory_search + memory_forget
        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": { "name": "memory_save", "arguments": { "text": "Staging server runs on port 9090" } } })).await;
        let saved = tool_json(&r);
        assert_eq!(saved["ok"], json!(true));
        assert_eq!(saved["path"], json!("MEMORY.md"));

        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": { "name": "memory_search", "arguments": { "query": "staging 9090" } } })).await;
        let found = tool_json(&r);
        assert_eq!(found["total"], json!(1));
        assert!(found["hits"][0]["text"].as_str().unwrap().contains("9090"));

        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": { "name": "memory_forget", "arguments": { "query": "9090" } } })).await;
        let forgotten = tool_json(&r);
        assert_eq!(forgotten["count"], json!(1));

        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": { "name": "memory_search", "arguments": { "query": "9090" } } })).await;
        assert_eq!(tool_json(&r)["total"], json!(0));

        // 8. team_memory save + list + remove
        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 12, "method": "tools/call", "params": { "name": "team_memory", "arguments": { "action": "save", "kind": "decision", "name": "Release day", "detail": "We ship on Tuesdays" } } })).await;
        let tm_saved = tool_json(&r);
        assert_eq!(tm_saved["status"], json!("accepted"));
        let entry_id = tm_saved["entry"]["id"].as_str().unwrap().to_owned();

        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 13, "method": "tools/call", "params": { "name": "team_memory", "arguments": { "action": "search", "query": "Tuesdays" } } })).await;
        assert_eq!(tool_json(&r)["count"], json!(1));

        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 14, "method": "tools/call", "params": { "name": "team_memory", "arguments": { "action": "remove", "id": entry_id } } })).await;
        assert_eq!(tool_json(&r)["ok"], json!(true));

        // 9. skills_list
        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 15, "method": "tools/call", "params": { "name": "skills_list", "arguments": {} } })).await;
        let skills_payload = tool_json(&r);
        let skill_rows = skills_payload["skills"].as_array().unwrap();
        assert!(skill_rows.iter().any(|s| s["name"] == json!("deploy-check")
            && s["path"].as_str().unwrap().ends_with("SKILL.md")));

        // 10. notifications_list & notifications_read
        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 16, "method": "tools/call", "params": { "name": "notifications_list", "arguments": { "unread_only": true } } })).await;
        let notifs = tool_json(&r);
        assert_eq!(notifs["total"], json!(1));
        let nid = notifs["notifications"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 17, "method": "tools/call", "params": { "name": "notifications_read", "arguments": { "id": nid } } })).await;
        assert_eq!(tool_json(&r)["ok"], json!(true));

        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 18, "method": "tools/call", "params": { "name": "notifications_list", "arguments": { "unread_only": true } } })).await;
        assert_eq!(tool_json(&r)["total"], json!(0));

        // 11. usage_limits
        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 19, "method": "tools/call", "params": { "name": "usage_limits", "arguments": { "scope": "bot", "period": "today" } } })).await;
        let usage = tool_json(&r);
        assert_eq!(usage["serverCaps"]["dailyUsd"].as_f64(), Some(25.0));
        assert_eq!(usage["botTotals"]["day"]["tokens"], json!(1350));

        // 12. trigger_info
        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 20, "method": "tools/call", "params": { "name": "trigger_info", "arguments": { "action": "list" } } })).await;
        let triggers = tool_json(&r);
        assert_eq!(triggers["routines"].as_array().unwrap().len(), 1);

        // 13. what_changed
        let (_, r) = post_rpc(&app, "agents", &tok, json!({ "jsonrpc": "2.0", "id": 21, "method": "tools/call", "params": { "name": "what_changed", "arguments": {} } })).await;
        let changed = tool_json(&r);
        assert!(changed["messageCount"].as_u64().unwrap() >= 1);

        // 14. create_options_card
        let (_, r) = post_rpc(&app, "agents", &tok, json!({
            "jsonrpc": "2.0", "id": 22, "method": "tools/call",
            "params": {
                "name": "create_options_card",
                "arguments": { "title": "Ship now?", "subtitle": "Choose an action", "options": ["Deploy", "Hold"] }
            }
        })).await;
        let card_res = tool_json(&r);
        let card_msg_id = card_res["messageId"].as_str().unwrap();
        let stored_card = app
            .store()
            .read_message(&alpha_thread, card_msg_id)
            .unwrap()
            .unwrap();
        assert_eq!(get_str(&stored_card, "kind"), Some("options"));

        // 15. post_to_thread (idempotent on reachable peer, refused on invisible peer)
        let (_, r) = post_rpc(&app, "agents", &tok, json!({
            "jsonrpc": "2.0", "id": 23, "method": "tools/call",
            "params": { "name": "post_to_thread", "arguments": { "thread_id": beta_thread, "message": "Heads up Beta", "delivery_id": "del-1" } }
        })).await;
        assert_eq!(tool_json(&r)["duplicate"], json!(false));
        let (_, r) = post_rpc(&app, "agents", &tok, json!({
            "jsonrpc": "2.0", "id": 24, "method": "tools/call",
            "params": { "name": "post_to_thread", "arguments": { "thread_id": beta_thread, "message": "Heads up Beta", "delivery_id": "del-1" } }
        })).await;
        assert_eq!(tool_json(&r)["duplicate"], json!(true));
        let (_, r_refused) = post_rpc(&app, "agents", &tok, json!({
            "jsonrpc": "2.0", "id": 25, "method": "tools/call",
            "params": { "name": "post_to_thread", "arguments": { "thread_id": secret_thread, "message": "Leak attempt" } }
        })).await;
        assert_eq!(r_refused["result"]["isError"], json!(true));

        // 16. coordinate_bots (refuses self-loop & invisible bot; dispatches to Beta via start_turn)
        let (_, r_self) = post_rpc(&app, "agents", &tok, json!({
            "jsonrpc": "2.0", "id": 26, "method": "tools/call",
            "params": { "name": "coordinate_bots", "arguments": { "bot_ids": [alpha_id], "message": "Loop" } }
        })).await;
        assert_eq!(r_self["result"]["isError"], json!(true));

        let (_, r_vis) = post_rpc(&app, "agents", &tok, json!({
            "jsonrpc": "2.0", "id": 27, "method": "tools/call",
            "params": { "name": "coordinate_bots", "arguments": { "bot_ids": [secret_id], "message": "Hi" } }
        })).await;
        assert_eq!(r_vis["result"]["isError"], json!(true));

        let (_, r_coord) = post_rpc(&app, "agents", &tok, json!({
            "jsonrpc": "2.0", "id": 28, "method": "tools/call",
            "params": { "name": "coordinate_bots", "arguments": { "bot_ids": [beta_id], "message": "Please verify staging" } }
        })).await;
        let coord = tool_json(&r_coord);
        assert_eq!(coord["ok"], json!(true));
        assert_eq!(coord["receipts"][0]["status"], json!("started"));

        // Wait briefly for Beta's mock turn to settle before cleanup.
        for _ in 0..100 {
            if !app.store().thread_busy(&beta_id, &beta_thread) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        app.sessions.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mcp_http_data_device_browser_computer_email_servers() {
        let dir = temp_place("orb-mcp-other");
        let cli = dir.join("fake-claude-cli.ts");
        write_mock_cli(&cli, false);

        // Seed paired phone BEFORE opening App so PhoneRegistry loads it.
        let now = now_ms();
        std::fs::write(
            dir.join("phones.json"),
            serde_json::to_string(&json!({
                "version": 1,
                "phones": [{
                    "key": "phone-key-1",
                    "owner": "owner",
                    "registration": {
                        "installId": "inst-1",
                        "name": "Test iPhone",
                        "platform": "ios",
                        "capabilities": ["calendar", "reminders"]
                    },
                    "registeredAt": now - 10_000,
                    "seen": now - 1_000,
                    "lastUsedAt": null
                }],
                "blocked": []
            }))
            .unwrap(),
        )
        .unwrap();

        let app = open_test_app(&dir, &cli, HashMap::new(), 18083);
        let (bot_id, thread_id) = {
            let mut store = app.store();
            let bot = create_test_bot(&mut store, "DataBot");
            (
                get_str(&bot, "id").unwrap().to_owned(),
                get_str(&bot, "threadId").unwrap().to_owned(),
            )
        };

        // Seed Data sheet.json with inline rows table + CSV-backed table.
        let bot_dir = dir.join("bots").join(&bot_id);
        let ws_dir = dir.join("workspaces").join(&bot_id);
        std::fs::create_dir_all(&bot_dir).unwrap();
        std::fs::create_dir_all(&ws_dir).unwrap();
        let csv_path = ws_dir.join("metrics.csv");
        std::fs::write(
            &csv_path,
            "env,metric,value\nprod,latency_ms,42\ndev,latency_ms,120\n",
        )
        .unwrap();
        std::fs::write(
            bot_dir.join("sheet.json"),
            serde_json::to_string_pretty(&json!({
                "version": 1,
                "botId": bot_id,
                "seq": 1,
                "updatedAt": "2026-12-04T00:00:00.000Z",
                "sources": [
                    {
                        "name": "sales",
                        "kind": "json",
                        "source": "inline",
                        "rowCount": 2,
                        "columns": [
                            { "name": "region", "type": "VARCHAR" },
                            { "name": "amount", "type": "INTEGER" }
                        ],
                        "rows": [
                            { "region": "us", "amount": 100 },
                            { "region": "eu", "amount": 250 }
                        ],
                        "loadedAt": "2026-12-04T00:00:00.000Z"
                    },
                    {
                        "name": "metrics",
                        "kind": "csv",
                        "source": csv_path.to_string_lossy(),
                        "rowCount": 2,
                        "columns": [
                            { "name": "env", "type": "VARCHAR" },
                            { "name": "metric", "type": "VARCHAR" },
                            { "name": "value", "type": "VARCHAR" }
                        ],
                        "loadedAt": "2026-12-04T00:00:00.000Z"
                    }
                ],
                "cards": []
            }))
            .unwrap(),
        )
        .unwrap();

        let gen_id = app.internal_caps().begin_generation(&thread_id, None);
        let data_tok = mint(&app, CapabilityKind::Data, &bot_id, &thread_id, &gen_id);
        let device_tok = mint(&app, CapabilityKind::Device, &bot_id, &thread_id, &gen_id);
        let browser_tok = mint(&app, CapabilityKind::Browser, &bot_id, &thread_id, &gen_id);
        let comp_tok = mint(&app, CapabilityKind::Computer, &bot_id, &thread_id, &gen_id);
        let email_tok = mint(&app, CapabilityKind::Email, &bot_id, &thread_id, &gen_id);

        // `data` server lifecycle: initialize, tools/list, data_tables, data_describe, data_query + write refusal
        let (_, init) = post_rpc(
            &app,
            "data",
            &data_tok,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
        )
        .await;
        assert_eq!(
            init["result"]["serverInfo"]["name"],
            json!("openmausbot-data")
        );

        let (_, r) = post_rpc(&app, "data", &data_tok, json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "data_tables", "arguments": {} } })).await;
        let tables = tool_json(&r);
        assert_eq!(tables["tables"].as_array().unwrap().len(), 2);

        let (_, r) = post_rpc(&app, "data", &data_tok, json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "data_describe", "arguments": { "table": "sales" } } })).await;
        let desc = tool_json(&r);
        assert_eq!(desc["rowCount"], json!(2));
        assert_eq!(desc["columns"].as_array().unwrap().len(), 2);

        let (_, r) = post_rpc(&app, "data", &data_tok, json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "data_query", "arguments": { "table": "sales", "filter": { "region": "eu" } } } })).await;
        let queried = tool_json(&r);
        assert_eq!(queried["returned"], json!(1));
        assert_eq!(queried["rows"][0]["amount"], json!(250));

        let (_, r) = post_rpc(&app, "data", &data_tok, json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "data_query", "arguments": { "sql": "SELECT metric, value FROM metrics WHERE env = 'prod' LIMIT 5" } } })).await;
        let csv_q = tool_json(&r);
        assert_eq!(csv_q["backing"], json!("file"));
        assert_eq!(csv_q["returned"], json!(1));
        assert_eq!(csv_q["rows"][0]["value"], json!("42"));

        let (_, r_write) = post_rpc(&app, "data", &data_tok, json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": { "name": "data_query", "arguments": { "sql": "DROP TABLE sales" } } })).await;
        assert_eq!(r_write["result"]["isError"], json!(true));

        // `device` server: initialize, tools/list, phone_list, phone_status
        let (_, init) = post_rpc(
            &app,
            "device",
            &device_tok,
            json!({ "jsonrpc": "2.0", "id": 10, "method": "initialize" }),
        )
        .await;
        assert_eq!(
            init["result"]["serverInfo"]["name"],
            json!("openmausbot-device")
        );
        let (_, r) = post_rpc(&app, "device", &device_tok, json!({ "jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": { "name": "phone_list", "arguments": {} } })).await;
        let phones = tool_json(&r);
        assert_eq!(phones["count"], json!(1));
        assert_eq!(phones["onlineCount"], json!(1));
        assert_eq!(
            phones["phones"][0]["registration"]["name"],
            json!("Test iPhone")
        );

        // `browser`, `computer`, `email` status tools
        let (_, r) = post_rpc(&app, "browser", &browser_tok, json!({ "jsonrpc": "2.0", "id": 12, "method": "tools/call", "params": { "name": "browser_status", "arguments": {} } })).await;
        assert_eq!(tool_json(&r)["enabled"], json!(true));

        let (_, r) = post_rpc(&app, "computer", &comp_tok, json!({ "jsonrpc": "2.0", "id": 13, "method": "tools/call", "params": { "name": "computer_status", "arguments": {} } })).await;
        assert_eq!(tool_json(&r)["heldByHuman"], json!(false));

        let (_, r) = post_rpc(&app, "email", &email_tok, json!({ "jsonrpc": "2.0", "id": 14, "method": "tools/call", "params": { "name": "email_status", "arguments": {} } })).await;
        assert_eq!(tool_json(&r)["state"], json!("signed-out"));

        app.sessions.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mock_cli_launch_mounts_http_mcp_with_live_tokens_and_real_engine_opt_in() {
        // Part A: Fixture CLI with OMB_MOUNT_HTTP_MCP=1 mounts agents + data with live Bearer tokens.
        let dir = temp_place("orb-mcp-launch");
        let cli = dir.join("fake-claude-cli.ts");
        write_mock_cli(&cli, true);
        let capture = dir.join("capture.json");
        let release = dir.join("release");
        let extra = HashMap::from([
            ("OMB_MOUNT_HTTP_MCP".to_owned(), "1".to_owned()),
            (
                "MOCK_CAPTURE_FILE".to_owned(),
                capture.to_string_lossy().into_owned(),
            ),
            (
                "MOCK_RELEASE_FILE".to_owned(),
                release.to_string_lossy().into_owned(),
            ),
        ]);
        let app = open_test_app(&dir, &cli, extra, 18765);
        let (bot_id, thread_id) = {
            let mut store = app.store();
            let bot = create_test_bot(&mut store, "MountBot");
            (
                get_str(&bot, "id").unwrap().to_owned(),
                get_str(&bot, "threadId").unwrap().to_owned(),
            )
        };

        accept_direct_send(
            &app,
            DirectSend {
                bot_id: bot_id.clone(),
                thread_id: thread_id.clone(),
                text: "Hello with HTTP MCP".to_owned(),
                ..DirectSend::default()
            },
        )
        .await
        .expect("start turn");

        // Wait for mock CLI to write capture file while the turn is held active.
        let mut captured: Option<Value> = None;
        for _ in 0..200 {
            if let Ok(raw) = std::fs::read_to_string(&capture)
                && let Ok(v) = serde_json::from_str::<Value>(&raw)
            {
                captured = Some(v);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let cap_json = captured.expect("mock CLI should write capture.json");
        assert_eq!(
            cap_json["mcpJson"]["mcpServers"]["agents"]["type"],
            json!("http")
        );
        assert_eq!(
            cap_json["mcpJson"]["mcpServers"]["agents"]["url"],
            json!("http://127.0.0.1:18765/api/internal/mcp-http/agents")
        );
        assert_eq!(
            cap_json["mcpJson"]["mcpServers"]["data"]["type"],
            json!("http")
        );
        assert_eq!(
            cap_json["mcpJson"]["mcpServers"]["data"]["url"],
            json!("http://127.0.0.1:18765/api/internal/mcp-http/data")
        );
        let allowed = cap_json["allowed"].as_str().expect("--allowedTools");
        assert!(allowed.contains("mcp__agents"), "allowed={allowed}");
        assert!(allowed.contains("mcp__data"), "allowed={allowed}");
        assert!(
            cap_json["noProxy"]
                .as_str()
                .is_some_and(|v| v.contains("127.0.0.1")),
            "NO_PROXY should bypass loopback"
        );

        // Extract the live Bearer tokens from --mcp-config and call BOTH servers while turn is live!
        let agents_auth = cap_json["mcpJson"]["mcpServers"]["agents"]["headers"]["Authorization"]
            .as_str()
            .expect("agents Authorization header");
        let data_auth = cap_json["mcpJson"]["mcpServers"]["data"]["headers"]["Authorization"]
            .as_str()
            .expect("data Authorization header");
        let agents_tok = agents_auth.strip_prefix("Bearer ").expect("Bearer prefix");
        let data_tok = data_auth.strip_prefix("Bearer ").expect("Bearer prefix");
        assert_eq!(agents_tok.len(), 48);
        assert_eq!(data_tok.len(), 48);

        let (st, r) = post_rpc(
            &app,
            "agents",
            agents_tok,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "list_bots", "arguments": {} } }),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(tool_json(&r)["bots"][0]["name"], json!("MountBot"));

        let (st, r) = post_rpc(
            &app,
            "data",
            data_tok,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "data_tables", "arguments": {} } }),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(tool_json(&r)["botId"], json!(bot_id));

        // Release the mock CLI so the turn finishes, then confirm the capability tokens are revoked.
        std::fs::write(&release, "go").unwrap();
        for _ in 0..200 {
            if !app.store().thread_busy(&bot_id, &thread_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!app.store().thread_busy(&bot_id, &thread_id));
        match call_mcp(
            &app,
            "POST",
            "/api/internal/mcp-http/agents",
            Some(agents_auth.to_owned()),
            r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
            false,
        )
        .await
        {
            Answer::Json(401, _) => {}
            _ => panic!("expected 401 once turn has ended"),
        }
        app.sessions.close_all();
        let _ = std::fs::remove_dir_all(&dir);

        // Part B: Non-fixture mock CLI requires OMB_ALLOW_REAL_ENGINE=1 and auto-mounts HTTP MCP.
        let dir2 = temp_place("orb-mcp-real");
        let real_mock_cli = dir2.join("mock-real-claude.cjs");
        write_mock_cli(&real_mock_cli, false);
        let capture2 = dir2.join("capture2.json");

        // Without OMB_ALLOW_REAL_ENGINE=1, Settings::load marks unported.
        std::fs::write(
            dir2.join("config.json"),
            serde_json::to_string(&json!({
                "instances": {
                    "claude": {
                        "driver": "claudeAgent",
                        "config": { "cli": real_mock_cli.to_string_lossy() }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let plain_env = HashMap::from([("TZ".to_owned(), "UTC".to_owned())]);
        let refused = Settings::load(&dir2, &plain_env).unwrap();
        assert!(refused.unported.is_some());
        assert!(!refused.engines["claude"].launch_is_ported());

        // With OMB_ALLOW_REAL_ENGINE=1 (and WITHOUT OMB_MOUNT_HTTP_MCP), launch succeeds and auto-mounts!
        let app2 = open_test_app(
            &dir2,
            &real_mock_cli,
            HashMap::from([
                ("OMB_ALLOW_REAL_ENGINE".to_owned(), "1".to_owned()),
                (
                    "MOCK_CAPTURE_FILE".to_owned(),
                    capture2.to_string_lossy().into_owned(),
                ),
            ]),
            18766,
        );
        let (bid2, tid2) = {
            let mut store = app2.store();
            let bot = create_test_bot(&mut store, "RealOptInBot");
            (
                get_str(&bot, "id").unwrap().to_owned(),
                get_str(&bot, "threadId").unwrap().to_owned(),
            )
        };
        accept_direct_send(
            &app2,
            DirectSend {
                bot_id: bid2.clone(),
                thread_id: tid2.clone(),
                text: "Hello real engine opt-in".to_owned(),
                ..DirectSend::default()
            },
        )
        .await
        .expect("start turn on opted-in non-fixture CLI");

        for _ in 0..200 {
            if !app2.store().thread_busy(&bid2, &tid2) && capture2.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let cap2: Value =
            serde_json::from_str(&std::fs::read_to_string(&capture2).expect("capture2")).unwrap();
        assert_eq!(
            cap2["mcpJson"]["mcpServers"]["agents"]["url"],
            json!("http://127.0.0.1:18766/api/internal/mcp-http/agents")
        );
        assert_eq!(
            cap2["mcpJson"]["mcpServers"]["data"]["url"],
            json!("http://127.0.0.1:18766/api/internal/mcp-http/data")
        );
        let allowed2 = cap2["allowed"].as_str().unwrap();
        assert!(allowed2.contains("mcp__agents") && allowed2.contains("mcp__data"));

        app2.sessions.close_all();
        let _ = std::fs::remove_dir_all(&dir2);

        // Part C: Fixture CLI WITHOUT OMB_MOUNT_HTTP_MCP=1 leaves mcp_http_servers empty (owned-diff parity).
        let dir3 = temp_place("orb-mcp-parity");
        let fix_cli = dir3.join("fake-claude-cli.ts");
        write_mock_cli(&fix_cli, false);
        let capture3 = dir3.join("capture3.json");
        let app3 = open_test_app(
            &dir3,
            &fix_cli,
            HashMap::from([(
                "MOCK_CAPTURE_FILE".to_owned(),
                capture3.to_string_lossy().into_owned(),
            )]),
            18767,
        );
        let (bid3, tid3) = {
            let mut store = app3.store();
            let bot = create_test_bot(&mut store, "ParityBot");
            (
                get_str(&bot, "id").unwrap().to_owned(),
                get_str(&bot, "threadId").unwrap().to_owned(),
            )
        };
        accept_direct_send(
            &app3,
            DirectSend {
                bot_id: bid3.clone(),
                thread_id: tid3.clone(),
                text: "Hello fixture parity".to_owned(),
                ..DirectSend::default()
            },
        )
        .await
        .expect("start fixture parity turn");
        for _ in 0..200 {
            if !app3.store().thread_busy(&bid3, &tid3) && capture3.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let cap3: Value =
            serde_json::from_str(&std::fs::read_to_string(&capture3).expect("capture3")).unwrap();
        assert!(
            cap3["mcpJson"].is_null(),
            "fixture without OMB_MOUNT_HTTP_MCP should not emit mcp.json: {cap3}"
        );
        assert!(
            cap3["allowed"].is_null(),
            "fixture without OMB_MOUNT_HTTP_MCP should not emit --allowedTools: {cap3}"
        );

        app3.sessions.close_all();
        let _ = std::fs::remove_dir_all(&dir3);
    }
}
