//! The agents catalog's `message_person` tool (`server/drivers/agents-person-tools.ts`).
//!
//! The tool checks its arguments and hands them to the internal route behind it
//! (`POST /api/internal/people/message`, `server/host/team-messages.ts`), which decides where the
//! message goes and refuses in words a bot can repeat; the tool reports what the route answered.
//! On a team `to` names a person; anywhere else there is one.
//!
//! The route is asked through a function the caller gives (the original's
//! `context.client.apiResponse`), so this module sends nothing itself.
//!
//! Replayed against answers recorded from the original (`scripts/record-k003.mjs`).

use serde_json::{Value, json};

use crate::js::{Obj, stringify, trim};
use crate::js_text::to_string;

/// `PERSON_TOOL_NAMES` (`server/drivers/agents-person-tools.ts:6`).
pub const PERSON_TOOL_NAMES: &[&str] = &["message_person"];

/// The internal route the tool asks.
pub const PERSON_MESSAGE_PATH: &str = "/api/internal/people/message";

/// `PERSON_TOOL_DEFINITIONS` (`server/drivers/agents-person-tools.ts:16-30`).
pub fn person_tool_definitions() -> Value {
    json!([
        {
            "name": "message_person",
            "description": "Reach a person in their Inbox, with news they may miss here or when asked to tell someone something. Their answer comes back here. Only what you write goes.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "to": { "type": "string", "maxLength": 254, "description": "On a team: their name or email." },
                    "message": { "type": "string", "maxLength": 2000, "description": "Complete on its own." },
                },
                "required": ["message"],
            },
        },
    ])
}

/// `ToolCallResult` (`server/drivers/agents-call.ts:47-51`) as this tool gives it: `isError` is set
/// only when true.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallResult {
    pub text: String,
    pub is_error: bool,
}

impl ToolCallResult {
    /// The object the original returns: `{ text }` or `{ text, isError: true }`.
    pub fn to_value(&self) -> Value {
        if self.is_error {
            json!({ "text": self.text, "isError": true })
        } else {
            json!({ "text": self.text })
        }
    }
}

/// `typeof value === "string" ? value.trim() : ""`.
fn trimmed_string(args: &Obj, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .map(|text| trim(text).to_owned())
        .unwrap_or_default()
}

/// `String(body[key] ?? fallback)`. Reading a property of a `null` body throws in the original;
/// the error is its words (`TypeError`).
fn body_text(body: &Value, key: &str, fallback: &str) -> Result<String, String> {
    match body {
        Value::Null => Err(format!("Cannot read properties of null (reading '{key}')")),
        Value::Object(map) => Ok(match map.get(key) {
            None | Some(Value::Null) => fallback.to_owned(),
            Some(value) => to_string(value),
        }),
        // A number, a string, a boolean or an array has no such property.
        _ => Ok(fallback.to_owned()),
    }
}

/// `callPersonTool` (`server/drivers/agents-person-tools.ts:8-14`).
///
/// `api_response(path, method, body)` is the original's `context.client.apiResponse(path, {
/// method, body })` and answers `(ok, body)`. `Err` carries the words of what the original throws
/// (only when the route answered the JSON text `null`).
pub fn call_person_tool(
    args: &Obj,
    api_response: &mut dyn FnMut(&str, &str, &str) -> (bool, Value),
) -> Result<ToolCallResult, String> {
    let to = trimmed_string(args, "to");
    let message = trimmed_string(args, "message");
    if message.is_empty() {
        return Ok(ToolCallResult {
            text: "message_person needs message.".to_owned(),
            is_error: true,
        });
    }
    let mut request = Obj::new();
    if !to.is_empty() {
        request.insert("to".into(), Value::String(to));
    }
    request.insert("message".into(), Value::String(message));
    let (ok, body) = api_response(
        PERSON_MESSAGE_PATH,
        "POST",
        &stringify(&Value::Object(request)),
    );
    if ok {
        Ok(ToolCallResult {
            text: body_text(&body, "text", "Passed on.")?,
            is_error: false,
        })
    } else {
        Ok(ToolCallResult {
            text: body_text(
                &body,
                "error",
                "The message could not be passed on. Try again shortly.",
            )?,
            is_error: true,
        })
    }
}
