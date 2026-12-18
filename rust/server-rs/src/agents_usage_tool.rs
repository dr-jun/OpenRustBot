//! `server/drivers/agents-usage-tool.ts`: the `usage_limits` tool of the bots' tool server: AI
//! subscription limits and reset times by default; with `scope: "bot"`, the bot's visible tokens,
//! estimated cost and usage cap headroom (UTC periods).
//!
//! `callUsageLimitsTool` asks the server one question over the tool server's client. Here it is the
//! two pure halves around that call: [`usage_limits_request`] checks the arguments and names the
//! path to ask (or answers the refusal), and [`usage_limits_answer`] words what the server answered.
//!
//! Who calls it (not wired here): the tool server's `callTool` (`server/drivers/agents-call.ts`),
//! which asks `GET /api/internal/engine-limits` (`?scope=bot[&period=…][&thread=this]`), and the
//! tool catalog (`server/drivers/agents-catalog.ts`), which lists [`usage_limits_tool_definition`].

use serde_json::{Map, Value, json};

use crate::js::trim;
use crate::js_text::to_string;

/// `USAGE_LIMITS_TOOL`.
pub const USAGE_LIMITS_TOOL: &str = "usage_limits";

/// The route the tool asks.
pub const ENGINE_LIMITS_PATH: &str = "/api/internal/engine-limits";

/// `ToolCallResult` as this tool answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallResult {
    pub text: String,
    pub is_error: bool,
}

impl ToolCallResult {
    /// As the original's object: `{ text }`, or `{ text, isError: true }`.
    pub fn to_value(&self) -> Value {
        if self.is_error {
            json!({ "text": self.text, "isError": true })
        } else {
            json!({ "text": self.text })
        }
    }
}

/// `optionalChoice`: a string trimmed and lowercased (blank is none); any other value as it is,
/// `null` being none.
enum Choice {
    Text(String),
    /// A value that is no string: never one of the words.
    Other,
}

impl Choice {
    fn is(&self, word: &str) -> bool {
        matches!(self, Choice::Text(text) if text == word)
    }
}

fn optional_choice(value: Option<&Value>) -> Option<Choice> {
    match value? {
        Value::Null => None,
        Value::String(text) => {
            let text = trim(text).to_lowercase();
            (!text.is_empty()).then_some(Choice::Text(text))
        }
        _ => Some(Choice::Other),
    }
}

fn refusal(message: &str) -> ToolCallResult {
    ToolCallResult {
        text: format!(
            "{message} Try {{}} for subscription limits or {{\"scope\":\"bot\",\"period\":\"today\",\"thread\":\"this\"}} for bot usage."
        ),
        is_error: true,
    }
}

/// The first half of `callUsageLimitsTool(context, args)`: the path the tool asks the server, or the
/// refusal it answers without asking.
pub fn usage_limits_request(args: &Map<String, Value>) -> Result<String, ToolCallResult> {
    let scope = optional_choice(args.get("scope"));
    let period = optional_choice(args.get("period"));
    let thread = optional_choice(args.get("thread"));
    if let Some(scope) = &scope
        && !scope.is("subscription")
        && !scope.is("bot")
    {
        return Err(refusal("scope must be subscription or bot."));
    }
    let bot = scope.as_ref().is_some_and(|scope| scope.is("bot"));
    if !bot && (period.is_some() || thread.is_some()) {
        return Err(refusal("period and thread require scope: bot."));
    }
    if let Some(period) = &period
        && !period.is("today")
        && !period.is("month")
    {
        return Err(refusal("period must be today or month."));
    }
    if let Some(thread) = &thread
        && !thread.is("this")
    {
        return Err(refusal("thread must be this or omitted."));
    }
    if !bot {
        return Ok(ENGINE_LIMITS_PATH.to_owned());
    }
    // `new URLSearchParams({ scope: "bot", period?, thread? })`: each value is a plain word here.
    let mut query = "scope=bot".to_owned();
    for (key, choice) in [("period", &period), ("thread", &thread)] {
        if let Some(Choice::Text(text)) = choice {
            query.push_str(&format!("&{key}={text}"));
        }
    }
    Ok(format!("{ENGINE_LIMITS_PATH}?{query}"))
}

/// `body[key]` as JavaScript reads it of what `JSON.parse` gave; `Err` with V8's words where it
/// throws (a body of `null`).
fn read<'a>(body: &'a Value, key: &str) -> Result<Option<&'a Value>, String> {
    match body {
        Value::Null => Err(format!("Cannot read properties of null (reading '{key}')")),
        Value::Object(map) => Ok(map.get(key).filter(|value| !value.is_null())),
        _ => Ok(None),
    }
}

/// The second half: the tool's answer from the server's (`ok` is a 2xx status, `body` what
/// `JSON.parse` read of the response, `{}` when it read nothing). `Err` is the message of what the
/// original throws instead, which the tool server reports as the call's error.
pub fn usage_limits_answer(ok: bool, body: &Value) -> Result<ToolCallResult, String> {
    Ok(if ok {
        ToolCallResult {
            text: read(body, "text")?.map(to_string).unwrap_or_default(),
            is_error: false,
        }
    } else {
        ToolCallResult {
            text: read(body, "error")?.map_or_else(
                || "Usage limits could not be read. Try again shortly.".to_owned(),
                to_string,
            ),
            is_error: true,
        }
    })
}

/// `USAGE_LIMITS_TOOL_DEFINITION`.
pub fn usage_limits_tool_definition() -> Value {
    json!({
        "name": USAGE_LIMITS_TOOL,
        "description": "AI subscription limits and reset times by default. With scope bot, read this bot's visible tokens, estimated cost and usage cap headroom. Bot periods use UTC.",
        "inputSchema": { "type": "object", "additionalProperties": false, "properties": {
            "scope": { "type": "string", "enum": ["subscription", "bot"], "default": "subscription" },
            "period": { "type": "string", "enum": ["today", "month"], "description": "Bot scope only. Defaults to today." },
            "thread": { "type": "string", "enum": ["this"], "description": "Bot scope only. Omit for all visible conversations." },
        } },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arguments_name_the_question() {
        let args = |value: Value| value.as_object().cloned().unwrap();
        assert_eq!(
            usage_limits_request(&args(json!({}))),
            Ok("/api/internal/engine-limits".to_owned())
        );
        assert_eq!(
            usage_limits_request(&args(
                json!({ "scope": " BOT ", "period": "Month", "thread": "this" })
            )),
            Ok("/api/internal/engine-limits?scope=bot&period=month&thread=this".to_owned())
        );
        assert!(usage_limits_request(&args(json!({ "period": "today" }))).is_err());
        assert_eq!(
            usage_limits_answer(true, &Value::Null),
            Err("Cannot read properties of null (reading 'text')".to_owned())
        );
    }
}
