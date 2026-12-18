//! What [`crate::usage_trace_detail`] and [`crate::usage_trace`] read of `shared/tool-surface.ts`:
//! `TOOL_NAMESPACE`, the prefix of a tool's name that says which server it came from, and
//! `toolSurfaceKind`, the screen place a tool acted on. The rest of that file
//! (`screenTouchingTool`, `screenSurfaceForTool`) is not ported here.

use crate::js_text::pattern;

// Legacy MCP namespaces, or a desktop `server__tool` name under the MCP_NAME rule.
pattern!(
    tool_namespace,
    r"^(?:mcp__.+?|[a-z][a-z0-9_-]{0,31})__",
    false
);

/// `name.replace(TOOL_NAMESPACE, "")`: the tool's name without its server's prefix.
pub fn without_namespace(name: &str) -> String {
    tool_namespace().strip_first(name)
}

/// `SCREEN_TOUCHING_TOOLS`: tools whose completion can change what a screen shows.
pub const SCREEN_TOUCHING_TOOLS: &[&str] = &[
    // cloud boat / remote computer
    "screenshot",
    "click",
    "type_text",
    "press_key",
    "key_press",
    "scroll",
    "computer_batch",
    "open_url",
    "browser_click",
    "browser_fill",
    // built-in browser: the Electron surface's names, from older remote harnesses
    "browser_navigate",
    "browser_type",
    "browser_press",
    "browser_scroll",
    "browser_hover",
    "browser_drag",
    "browser_select_option",
    "browser_back",
    "browser_forward",
    "browser_screenshot",
    // built-in browser: agent-browser's names, and the new browser's
    "agent_browser_open",
    "agent_browser_click",
    "agent_browser_fill",
    "agent_browser_type",
    "agent_browser_press",
    "agent_browser_select",
    "agent_browser_check",
    "agent_browser_screenshot",
    "agent_browser_hover",
    "agent_browser_upload",
    "agent_browser_navigate",
    "agent_browser_drag",
    "agent_browser_scroll",
    "agent_browser_tabs",
    "agent_browser_dialog",
    "agent_browser_eval",
    // Cua Driver (local Mac, Local VM, VPS)
    "double_click",
    "right_click",
    "drag",
    "hotkey",
    "move_cursor",
    "launch_app",
    "bring_to_front",
    "zoom",
];

/// `toolSurfaceKind(toolName)`: `"browser"`, `"computer"`, or none for a tool of no screen place.
pub fn tool_surface_kind(tool_name: &str) -> Option<&'static str> {
    let name = tool_name.to_lowercase();
    if name.starts_with("mcp__browser__") || name.starts_with("browser__") {
        return Some("browser");
    }
    if name.starts_with("mcp__computer__")
        || name.starts_with("computer__")
        || name.starts_with("computer_")
    {
        return Some("computer");
    }
    let bare = without_namespace(&name);
    if bare == "browser_click" || bare == "browser_fill" {
        return Some("computer");
    }
    if bare.starts_with("agent_browser_") || bare.starts_with("browser_") {
        return Some("browser");
    }
    SCREEN_TOUCHING_TOOLS
        .contains(&bare.as_str())
        .then_some("computer")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prefix_is_the_originals() {
        assert_eq!(without_namespace("mcp__agents__use_tool"), "use_tool");
        assert_eq!(without_namespace("agents__call_tool"), "call_tool");
        assert_eq!(without_namespace("use_tool"), "use_tool");
        assert_eq!(without_namespace("Agents__x"), "Agents__x");
    }

    #[test]
    fn the_surface_is_read_from_the_name() {
        assert_eq!(tool_surface_kind("mcp__browser__snapshot"), Some("browser"));
        assert_eq!(tool_surface_kind("computer_exec"), Some("computer"));
        assert_eq!(tool_surface_kind("mcp__x__browser_click"), Some("computer"));
        assert_eq!(tool_surface_kind("Agent_Browser_Open"), Some("browser"));
        assert_eq!(tool_surface_kind("click"), Some("computer"));
        assert_eq!(tool_surface_kind("bash"), None);
    }
}
