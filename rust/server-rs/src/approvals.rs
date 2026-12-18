//! Approval policy, auto-approval verdicts, shell command identity, provider MCP tool grant keys,
//! outbound-action guards, and own-file read checks (`server/auto-approve.ts`,
//! `server/drivers/permission-command.ts`, `server/own-file-reads.ts`,
//! `server/provider-tool-allow.ts`, `packages/phone-protocol/src/outbound.ts`).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::js::{Obj, stringify_raw, trim};

const BUILTIN_SERVERS: [&str; 8] = [
    "composio", "own_apps", "agents", "browser", "data", "device", "email", "dweb",
];
const CONTROLS_A_DEVICE: [&str; 3] = ["computer", "phone", "openmausbot_phone"];
const CONTROL_TOOLS: [&str; 1] = ["agents:shared_computer"];

const SEND_VERBS: [&str; 20] = [
    "SEND",
    "SENDS",
    "REPLY",
    "RESPOND",
    "FORWARD",
    "POST",
    "PUBLISH",
    "TWEET",
    "RETWEET",
    "BROADCAST",
    "INVITE",
    "SHARE",
    "REFUND",
    "CHARGE",
    "PAY",
    "PAYOUT",
    "TRANSFER",
    "BUY",
    "PURCHASE",
    "DIAL",
];
const CREATE_VERBS: [&str; 5] = ["CREATE", "CREATION", "ADD", "NEW", "MAKE"];
const SENT_NOUNS: [&str; 12] = [
    "MESSAGE", "COMMENT", "POST", "EMAIL", "MAIL", "INVOICE", "PAYMENT", "REFUND", "REPLY",
    "TWEET", "DM", "CALL",
];
const READ_VERBS: [&str; 12] = [
    "GET", "LIST", "FETCH", "SEARCH", "READ", "FIND", "RETRIEVE", "LOOKUP", "DOWNLOAD", "VIEW",
    "CHECK", "COUNT",
];
const KNOWN_READ_SLUGS: [&str; 8] = [
    "GMAIL_FETCH_EMAILS",
    "GMAIL_GET_PROFILE",
    "GMAIL_FETCH_MESSAGE_BY_MESSAGE_ID",
    "GMAIL_FETCH_MESSAGE_BY_THREAD_ID",
    "GOOGLECALENDAR_EVENTS_LIST",
    "GOOGLECALENDAR_EVENTS_GET",
    "GOOGLECALENDAR_FIND_EVENT",
    "GOOGLECALENDAR_LIST_CALENDARS",
];

fn is_connected_apps_server(server: &str) -> bool {
    server == "composio" || server == "own_apps"
}

fn action_tokens(name: &str) -> Vec<String> {
    static SLUG_PREFIX: OnceLock<Regex> = OnceLock::new();
    static CAMEL_SPLIT: OnceLock<Regex> = OnceLock::new();

    let action = if let Some(rest) = name.strip_prefix("mcp__") {
        let mut parts = rest.split("__");
        let server = parts.next().unwrap_or("");
        let action_part = parts.collect::<Vec<_>>().join("_");
        if is_connected_apps_server(server) {
            return action_tokens(&action_part);
        }
        action_part
    } else if SLUG_PREFIX
        .get_or_init(|| Regex::new(r"^(?:[A-Z][A-Z0-9]*|_[A-Z0-9]+)_[A-Z0-9_]+$").expect("slug"))
        .is_match(name)
    {
        let start = usize::from(name.starts_with('_'));
        match name[start..].find('_') {
            Some(pos) => name[start + pos + 1..].to_owned(),
            None => name.to_owned(),
        }
    } else {
        name.to_owned()
    };

    let split = CAMEL_SPLIT
        .get_or_init(|| Regex::new(r"([a-z0-9])([A-Z])").expect("camel"))
        .replace_all(&action, "${1}_${2}")
        .to_uppercase();
    split
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `isReadOnlyTool` (`packages/phone-protocol/src/outbound.ts:84-88`).
pub fn is_read_only_tool(name: &str) -> bool {
    let bare = name
        .strip_prefix("mcp__composio__")
        .or_else(|| name.strip_prefix("mcp__own_apps__"))
        .unwrap_or(name);
    if KNOWN_READ_SLUGS.contains(&bare) {
        return true;
    }
    let tokens = action_tokens(name);
    tokens
        .first()
        .is_some_and(|first| READ_VERBS.contains(&first.as_str()))
}

/// `isOutboundTool` (`packages/phone-protocol/src/outbound.ts:94-105`).
pub fn is_outbound_tool(name: &str) -> bool {
    static RAW_API: OnceLock<Regex> = OnceLock::new();
    static AGENTS_X_READS: OnceLock<Regex> = OnceLock::new();

    if name == "COMPOSIO_PROXY_EXECUTE"
        || RAW_API
            .get_or_init(|| Regex::new(r"^mcp__.+__invoke_api_endpoint$").expect("raw api"))
            .is_match(name)
    {
        return true;
    }
    if AGENTS_X_READS
        .get_or_init(|| {
            Regex::new(r"^(?:mcp__agents__|agents__|agents_)?x_(?:search|user_posts|post|profile)$")
                .expect("agents x")
        })
        .is_match(name)
    {
        return false;
    }
    let tokens = action_tokens(name);
    if tokens.is_empty() || is_read_only_tool(name) {
        return false;
    }
    if tokens.iter().any(|tok| SEND_VERBS.contains(&tok.as_str())) {
        return true;
    }
    if tokens.iter().any(|tok| tok == "DRAFT") {
        return false;
    }
    tokens
        .iter()
        .any(|tok| CREATE_VERBS.contains(&tok.as_str()))
        && tokens.iter().any(|tok| SENT_NOUNS.contains(&tok.as_str()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderMcpTool {
    pub server: String,
    pub tool: String,
}

/// `providerMcpTool` (`server/provider-tool-allow.ts:25-30`).
pub fn provider_mcp_tool(name: &str) -> Option<ProviderMcpTool> {
    let rest = name.strip_prefix("mcp__")?;
    let mut parts = rest.split("__");
    let server = parts.next().filter(|s| !s.is_empty())?;
    let tool = parts.collect::<Vec<_>>().join("__");
    if tool.is_empty() {
        return None;
    }
    Some(ProviderMcpTool {
        server: server.to_owned(),
        tool,
    })
}

/// `providerToolConfig` (`server/provider-tool-allow.ts:14-17`).
pub fn provider_tool_config(server: &str, configured: &Obj) -> Option<Value> {
    if let Some(value) = configured.get(server) {
        return Some(value.clone());
    }
    BUILTIN_SERVERS
        .contains(&server)
        .then(|| json!({ "builtin": server }))
}

/// `providerToolAllowKey` (`server/provider-tool-allow.ts:33-43`).
pub fn provider_tool_allow_key(
    provider_instance_id: &str,
    name: &str,
    server_config: Option<&Value>,
) -> Option<String> {
    let parsed = provider_mcp_tool(name)?;
    let server_config = server_config?;
    if provider_instance_id.is_empty() || is_outbound_tool(name) {
        return None;
    }
    if CONTROLS_A_DEVICE.contains(&parsed.server.as_str())
        || CONTROL_TOOLS.contains(&format!("{}:{}", parsed.server, parsed.tool).as_str())
    {
        return None;
    }
    let serialized = stringify_raw(server_config);
    let digest = Sha256::digest(serialized.as_bytes());
    let fingerprint: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    Some(format!(
        "provider-tool:{provider_instance_id}:{}:{}:{fingerprint}",
        parsed.server, parsed.tool
    ))
}

/// `savedToolGrant` (`server/provider-tool-allow.ts:48-50`).
pub fn saved_tool_grant(key: Option<&str>, lists: &[Option<&Value>]) -> bool {
    let Some(key) = key else {
        return false;
    };
    lists.iter().any(|list| {
        list.and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(key)))
    })
}

/// `permissionCommand` (`server/drivers/permission-command.ts:8-12`).
pub fn permission_command(command: Option<&Value>, cwd: Option<&str>) -> Option<(String, String)> {
    let cmd = command?.as_str()?;
    if trim(cmd).is_empty() || cmd.contains('\0') {
        return None;
    }
    let cwd = cwd?;
    if !cwd.starts_with('/') || cwd.contains('\0') {
        return None;
    }
    Some((cmd.to_owned(), cwd.to_owned()))
}

fn floor_command_line(command: Option<&Value>) -> Option<String> {
    static BARE_WORD: OnceLock<Regex> = OnceLock::new();
    match command? {
        Value::String(s) => (!trim(s).is_empty()).then(|| s.clone()),
        Value::Array(arr) if !arr.is_empty() => {
            let bare = BARE_WORD.get_or_init(|| Regex::new(r"^[\w@%+=:,./-]+$").expect("bare"));
            let mut words = Vec::with_capacity(arr.len());
            for item in arr {
                let word = item.as_str()?;
                if bare.is_match(word) {
                    words.push(word.to_owned());
                } else {
                    words.push(format!("'{}'", word.replace('\'', "'\\''")));
                }
            }
            Some(words.join(" "))
        }
        _ => None,
    }
}

/// `shellRequest` (`server/drivers/permission-command.ts:25-27`).
pub fn shell_request(
    command: Option<&Value>,
    cwd: Option<&str>,
) -> (Option<(String, String)>, Option<String>) {
    (
        permission_command(command, cwd),
        floor_command_line(command),
    )
}

/// `permissionLaunchCwd` (`server/drivers/permission-command.ts:34-36`).
pub fn permission_launch_cwd(cwd: &Path) -> Option<String> {
    std::fs::canonicalize(cwd)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// `readToolPaths` (`server/own-file-reads.ts:71-79`).
pub fn read_tool_paths(tool: &str, input: &Value) -> Option<Vec<String>> {
    let fields = input.as_object()?;
    let path = match tool {
        "Read" => fields.get("file_path"),
        "NotebookRead" => fields.get("notebook_path"),
        "Grep" | "LS" => fields.get("path"),
        "Glob" => {
            let pattern = fields.get("pattern")?.as_str()?;
            if pattern.starts_with('/') || pattern.split(['/', '\\']).any(|seg| seg == "..") {
                return None;
            }
            fields.get("path")
        }
        _ => return None,
    };
    let path = path?.as_str()?;
    path.starts_with('/').then(|| vec![path.to_owned()])
}

struct ReaderSpec {
    flags: &'static str,
    valued: Option<&'static str>,
    pattern: bool,
    script: Option<&'static str>,
}

fn reader_spec(name: &str) -> Option<ReaderSpec> {
    Some(match name {
        "cat" => ReaderSpec {
            flags: r"^-[nbsvAET]+$",
            valued: None,
            pattern: false,
            script: None,
        },
        "head" | "tail" => ReaderSpec {
            flags: r"^-(?:[nqv]+|\d+)$",
            valued: Some(r"^-[nc]$"),
            pattern: false,
            script: None,
        },
        "wc" => ReaderSpec {
            flags: r"^-[lwcmL]+$",
            valued: None,
            pattern: false,
            script: None,
        },
        "ls" => ReaderSpec {
            flags: r"^-[laAhRt1SrdFpG]+$",
            valued: None,
            pattern: false,
            script: None,
        },
        "nl" => ReaderSpec {
            flags: r"^-[ba]+$",
            valued: None,
            pattern: false,
            script: None,
        },
        "stat" => ReaderSpec {
            flags: r"^-L$",
            valued: None,
            pattern: false,
            script: None,
        },
        "grep" => ReaderSpec {
            flags: r"^-(?:[nilcrvwxHhEFsoq]+|-color=never)$",
            valued: Some(r"^-[ABCm]$"),
            pattern: true,
            script: None,
        },
        "rg" => ReaderSpec {
            flags: r"^-(?:[nilcvwxHhFsS]+|-no-heading|-color=never)$",
            valued: Some(r"^-[ABCmg]$"),
            pattern: true,
            script: None,
        },
        "sed" => ReaderSpec {
            flags: r"^-n$",
            valued: None,
            pattern: false,
            script: Some(r"^(?:\d+|\$)(?:,(?:\d+|\$))?p$"),
        },
        _ => return None,
    })
}

fn plain_shell_words(command: &str) -> Option<Vec<String>> {
    if command.contains(['\0', '\r', '\n']) {
        return None;
    }
    let bytes = trim(command).as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let word = match bytes[i] {
            b'\'' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                if i >= bytes.len() {
                    return None;
                }
                let s = std::str::from_utf8(&bytes[start..i]).ok()?.to_owned();
                i += 1;
                s
            }
            b'"' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'"' {
                    if matches!(bytes[i], b'$' | b'`' | b'\\' | b'!') {
                        return None;
                    }
                    i += 1;
                }
                if i >= bytes.len() {
                    return None;
                }
                let s = std::str::from_utf8(&bytes[start..i]).ok()?.to_owned();
                i += 1;
                s
            }
            _ => {
                let start = i;
                while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t') {
                    let b = bytes[i];
                    let ok = b.is_ascii_alphanumeric()
                        || matches!(
                            b,
                            b'_' | b'.'
                                | b'/'
                                | b'~'
                                | b'+'
                                | b'@'
                                | b'%'
                                | b':'
                                | b','
                                | b'='
                                | b'-'
                        );
                    if !ok {
                        return None;
                    }
                    i += 1;
                }
                let s = std::str::from_utf8(&bytes[start..i]).ok()?;
                if s.contains('~') || s.starts_with('=') {
                    return None;
                }
                s.to_owned()
            }
        };
        if i < bytes.len() && !matches!(bytes[i], b' ' | b'\t') {
            return None;
        }
        out.push(word);
    }
    (!out.is_empty()).then_some(out)
}

/// `readOnlyPaths` (`server/own-file-reads.ts:45-67`).
pub fn read_only_paths(command: &str) -> Option<Vec<String>> {
    let parts = plain_shell_words(command)?;
    let (name, rest) = parts.split_first()?;
    let spec = reader_spec(name)?;
    let flags_re = Regex::new(spec.flags).ok()?;
    let valued_re = spec.valued.and_then(|p| Regex::new(p).ok());
    let script_re = spec.script.and_then(|p| Regex::new(p).ok());
    let mut paths = Vec::new();
    let mut pattern_taken = !spec.pattern;
    let mut script_taken = spec.script.is_none();
    let mut end_of_flags = false;
    let mut index = 0usize;
    while index < rest.len() {
        let word = &rest[index];
        if !end_of_flags && word == "--" {
            end_of_flags = true;
            index += 1;
            continue;
        }
        if !end_of_flags && word.starts_with('-') && word != "-" {
            if valued_re.as_ref().is_some_and(|re| re.is_match(word)) {
                index += 2;
                if index > rest.len() {
                    return None;
                }
                continue;
            }
            if !flags_re.is_match(word) {
                return None;
            }
            index += 1;
            continue;
        }
        if !script_taken {
            if !script_re.as_ref().is_some_and(|re| re.is_match(word)) {
                return None;
            }
            script_taken = true;
            index += 1;
            continue;
        }
        if !pattern_taken {
            pattern_taken = true;
            index += 1;
            continue;
        }
        if word == "-" {
            return None;
        }
        paths.push(word.clone());
        index += 1;
    }
    (script_taken && pattern_taken && !paths.is_empty()).then_some(paths)
}

fn own_read_roots(data_dir: &Path, bot_id: &str) -> Vec<PathBuf> {
    if bot_id.is_empty()
        || bot_id.len() > 128
        || !bot_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Vec::new();
    }
    [
        data_dir.join("workspaces").join(bot_id),
        data_dir.join("task-workspaces").join(bot_id),
        data_dir.join("bots").join(bot_id).join("SOUL.md"),
    ]
    .into_iter()
    .filter_map(|p| std::fs::canonicalize(p).ok())
    .collect()
}

fn reads_only(paths: &[String], cwd: &Path, roots: &[PathBuf]) -> bool {
    if paths.is_empty() || roots.is_empty() {
        return false;
    }
    paths.iter().all(|path| {
        let candidate = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            cwd.join(path)
        };
        std::fs::canonicalize(candidate)
            .ok()
            .is_some_and(|full| roots.iter().any(|root| full.starts_with(root)))
    })
}

/// `readsOwnFiles` (`server/own-file-reads.ts:116-121`).
pub fn reads_own_files(
    data_dir: &Path,
    bot_id: &str,
    command: Option<(&str, &str)>,
    reads: Option<&[String]>,
) -> bool {
    let roots = own_read_roots(data_dir, bot_id);
    if let Some(paths) = reads.filter(|r| !r.is_empty()) {
        return reads_only(paths, Path::new("/"), &roots);
    }
    if let Some((cmd, cwd)) = command
        && let Some(paths) = read_only_paths(cmd)
    {
        return reads_only(&paths, Path::new(cwd), &roots);
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoVerdict {
    pub approve: Option<String>,
    pub source: &'static str,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AutoVerdictContext {
    pub requires_explicit_approval: bool,
    pub command_allowed: bool,
    pub tool_allowed: bool,
    pub own_files_read: bool,
}

fn bare_tool_name(tool: &str) -> String {
    static MCP_PREFIX: OnceLock<Regex> = OnceLock::new();
    MCP_PREFIX
        .get_or_init(|| Regex::new(r"^mcp__[^_]+__").expect("mcp prefix"))
        .replace(tool, "")
        .to_lowercase()
}

/// `autoVerdict` (`server/auto-approve.ts:94-123`).
pub fn auto_verdict(mode: &str, tool: &str, context: AutoVerdictContext) -> AutoVerdict {
    let bare = bare_tool_name(tool);
    if matches!(bare.as_str(), "askuserquestion" | "ask_user") {
        return AutoVerdict {
            approve: None,
            source: "no-grant",
        };
    }
    if mode == "full" {
        return AutoVerdict {
            approve: Some(format!("approved {tool} (full access)")),
            source: "full-access",
        };
    }
    if context.requires_explicit_approval {
        return AutoVerdict {
            approve: None,
            source: "explicit-approval-block",
        };
    }
    if is_outbound_tool(tool) {
        return AutoVerdict {
            approve: None,
            source: "outbound-guard",
        };
    }
    if context.command_allowed {
        return AutoVerdict {
            approve: Some(format!("approved {tool} (saved command)")),
            source: "command-allowlist",
        };
    }
    if context.tool_allowed {
        return AutoVerdict {
            approve: Some(format!("approved {tool} (always allowed)")),
            source: "tool-allowlist",
        };
    }
    if context.own_files_read {
        return AutoVerdict {
            approve: Some(format!("approved {tool} (its own files)")),
            source: "own-files",
        };
    }
    if mode == "auto"
        && matches!(
            bare.as_str(),
            "websearch" | "web_search" | "web-search" | "search_web"
        )
    {
        return AutoVerdict {
            approve: Some(format!("approved {tool} (web search)")),
            source: "web-search",
        };
    }
    if mode == "auto" || mode == "custom" {
        return AutoVerdict {
            approve: None,
            source: "native-approval",
        };
    }
    AutoVerdict {
        approve: None,
        source: "no-grant",
    }
}

/// `approvalHeldNote` (`server/auto-approve.ts:148-157`).
pub fn approval_held_note(source: Option<&str>, permission: bool) -> Option<&'static str> {
    if !permission {
        return None;
    }
    match source {
        Some("outbound-guard") => Some("approval.held.outbound"),
        Some("explicit-approval-block") => Some("approval.held.sandbox"),
        Some("native-approval") => Some("approval.held.native"),
        _ => None,
    }
}

/// `approvalHeldReason` (`server/auto-approve.ts:137-144, 159-165`).
pub fn approval_held_reason(source: Option<&str>, permission: bool) -> Option<&'static str> {
    match approval_held_note(source, permission)? {
        "approval.held.outbound" => {
            Some("This sends something on your behalf, so it asks you first.")
        }
        "approval.held.native" => Some("The provider requires your approval for this action."),
        "approval.held.sandbox" => Some(
            "This loosens the AI's own safety limits, so only Full access can approve it automatically.",
        ),
        _ => None,
    }
}

/// `undeliveredApprovalTool` (`server/auto-approve.ts:126-134`).
pub fn undelivered_approval_tool(outcome: &str, source: &str) -> Value {
    if outcome != "rejected" {
        return crate::turn::failed_turn_tool(
            "could not deliver approval to the provider; retry the task after reconnecting.",
        );
    }
    let grant = match source {
        "command-allowlist" => "the saved command permission",
        "tool-allowlist" => "the saved tool permission",
        _ => "Full access",
    };
    json!({
        "name": format!("The provider rejected this action despite {grant}."),
        "ok": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbound_detection_matches_original_rules() {
        assert!(is_outbound_tool("mcp__email__send_email"));
        assert!(is_outbound_tool("GMAIL_SEND_EMAIL"));
        assert!(is_outbound_tool("COMPOSIO_PROXY_EXECUTE"));
        assert!(is_outbound_tool("mcp__telnyx__invoke_api_endpoint"));
        assert!(is_outbound_tool("mcp__slack__create_message"));
        assert!(!is_outbound_tool("mcp__email__create_draft"));
        assert!(!is_outbound_tool("GMAIL_FETCH_EMAILS"));
        assert!(!is_outbound_tool("mcp__agents__x_post"));
        assert!(!is_outbound_tool("Bash"));
        assert!(!is_outbound_tool("Read"));
        assert!(!is_outbound_tool("mcp__data__query"));
    }

    #[test]
    fn auto_verdict_covers_modes_grants_and_guards() {
        assert_eq!(
            auto_verdict("full", "Bash", AutoVerdictContext::default()),
            AutoVerdict {
                approve: Some("approved Bash (full access)".into()),
                source: "full-access",
            }
        );
        assert_eq!(
            auto_verdict(
                "ask",
                "Bash",
                AutoVerdictContext {
                    requires_explicit_approval: true,
                    command_allowed: true,
                    ..Default::default()
                }
            ),
            AutoVerdict {
                approve: None,
                source: "explicit-approval-block",
            }
        );
        assert_eq!(
            auto_verdict(
                "ask",
                "mcp__email__send_email",
                AutoVerdictContext {
                    tool_allowed: true,
                    ..Default::default()
                }
            ),
            AutoVerdict {
                approve: None,
                source: "outbound-guard",
            }
        );
        assert_eq!(
            auto_verdict(
                "ask",
                "Bash",
                AutoVerdictContext {
                    command_allowed: true,
                    ..Default::default()
                }
            ),
            AutoVerdict {
                approve: Some("approved Bash (saved command)".into()),
                source: "command-allowlist",
            }
        );
        assert_eq!(
            auto_verdict(
                "edits",
                "mcp__data__query",
                AutoVerdictContext {
                    tool_allowed: true,
                    ..Default::default()
                }
            ),
            AutoVerdict {
                approve: Some("approved mcp__data__query (always allowed)".into()),
                source: "tool-allowlist",
            }
        );
        assert_eq!(
            auto_verdict(
                "ask",
                "Read",
                AutoVerdictContext {
                    own_files_read: true,
                    ..Default::default()
                }
            ),
            AutoVerdict {
                approve: Some("approved Read (its own files)".into()),
                source: "own-files",
            }
        );
        assert_eq!(
            auto_verdict("auto", "WebSearch", AutoVerdictContext::default()),
            AutoVerdict {
                approve: Some("approved WebSearch (web search)".into()),
                source: "web-search",
            }
        );
        assert_eq!(
            auto_verdict("auto", "Bash", AutoVerdictContext::default()),
            AutoVerdict {
                approve: None,
                source: "native-approval",
            }
        );
        assert_eq!(
            auto_verdict("ask", "Bash", AutoVerdictContext::default()),
            AutoVerdict {
                approve: None,
                source: "no-grant",
            }
        );
        assert_eq!(
            auto_verdict("full", "ask_user", AutoVerdictContext::default()),
            AutoVerdict {
                approve: None,
                source: "no-grant",
            }
        );
    }

    #[test]
    fn provider_tool_allow_key_and_own_file_reads_behave_faithfully() {
        let cfg = provider_tool_config("data", &Obj::new());
        let key = provider_tool_allow_key("claude", "mcp__data__query", cfg.as_ref()).unwrap();
        assert!(key.starts_with("provider-tool:claude:data:query:"));
        assert!(saved_tool_grant(Some(&key), &[Some(&json!([key.clone()]))]));
        assert!(provider_tool_allow_key("claude", "mcp__computer__click", cfg.as_ref()).is_none());
        assert!(
            provider_tool_allow_key("claude", "mcp__email__send_email", cfg.as_ref()).is_none()
        );

        let dir = std::env::temp_dir().join(format!("orb-own-reads-{}", crate::js::new_id()));
        let ws = dir.join("workspaces").join("bot-1");
        std::fs::create_dir_all(&ws).unwrap();
        let mem = ws.join("MEMORY.md");
        std::fs::write(&mem, "notes").unwrap();
        let outside = dir.join("outside.txt");
        std::fs::write(&outside, "secret").unwrap();

        let reads_in = read_tool_paths("Read", &json!({ "file_path": mem.to_string_lossy() }));
        assert!(reads_own_files(&dir, "bot-1", None, reads_in.as_deref()));

        let reads_out = read_tool_paths("Read", &json!({ "file_path": outside.to_string_lossy() }));
        assert!(!reads_own_files(&dir, "bot-1", None, reads_out.as_deref()));

        assert!(reads_own_files(
            &dir,
            "bot-1",
            Some(("cat MEMORY.md", &ws.to_string_lossy())),
            None
        ));
        assert!(!reads_own_files(
            &dir,
            "bot-1",
            Some(("cat MEMORY.md && rm -rf /", &ws.to_string_lossy())),
            None
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
