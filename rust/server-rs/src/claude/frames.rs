use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::broker::{AskBehavior, AskResolutionSource, BrokerAsk};

/// One-shot acknowledgement attached to [`CliFrame::RequestResolved`] so `/respond` waits until
/// `turn.rs` broadcasts `request.resolved` and updates the card before patching `answeredText`.
#[derive(Debug, Clone)]
pub struct FrameAck(Arc<Mutex<Option<oneshot::Sender<()>>>>);

impl FrameAck {
    pub fn new(tx: oneshot::Sender<()>) -> Self {
        Self(Arc::new(Mutex::new(Some(tx))))
    }

    pub fn ack(&self) {
        if let Some(tx) = self.0.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = tx.send(());
        }
    }
}

impl PartialEq for FrameAck {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// A stream-json frame of a turn, as far as a plain turn needs it.
#[derive(Debug, Clone, PartialEq)]
pub enum CliFrame {
    Init {
        session_id: String,
        model: Option<String>,
        permission_mode: Option<String>,
    },
    /// `system/compact_boundary` (`server/drivers/claude.ts:1495-1496`): context compaction boundary.
    /// `is_subagent` is true when `parent_tool_use_id` is truthy (resets warm session notes without
    /// emitting `context.compacted` to the conversation).
    CompactBoundary { is_subagent: bool },
    /// What the CLI streams while a message is written (`stream_event`): a piece of the reply or of
    /// the thinking, a tool call's input as it grows, a model call's usage. The driver reads it.
    Stream { event: Value },
    /// An assistant message: its words (`firstText`: every text block, joined), its tool calls, its
    /// usage and its id. `api_error`: the CLI wrote the frame itself, to say a model call failed.
    /// `raw_frame`: the raw JSON frame for failure classification (`claude_limits`).
    Assistant {
        text: String,
        tools: Vec<Value>,
        usage: Option<Value>,
        id: Option<String>,
        api_error: bool,
        raw_frame: Value,
    },
    /// A user message's content blocks: the tool results.
    ToolResults { content: Vec<Value> },
    /// `rate_limit_event` (`server/drivers/claude.ts:1583-1585`): the CLI's `rate_limit_info`.
    RateLimit { info: Value },
    /// `tool_progress` (`server/drivers/claude.ts:1586-1589`): liveness heartbeat while a tool runs.
    ToolProgress,
    /// A permission or question ask opened via the thread's Unix socket broker (`ogb`).
    RequestOpened(BrokerAsk),
    /// A pending permission or question ask resolved (by user, timeout, or system end).
    RequestResolved {
        ask: BrokerAsk,
        behavior: AskBehavior,
        source: AskResolutionSource,
        ack: Option<FrameAck>,
    },
    /// `cost`: `total_cost_usd` as the CLI reports it, the session's running total; the pool
    /// passes it on as this turn's cost. `stop_reason`: what the driver reads as the turn's reason,
    /// which for an error result is its `terminal_reason` or `subtype` first.
    Result {
        is_error: bool,
        stop_reason: Option<String>,
        cost: Option<f64>,
        usage: Option<Value>,
        model_usage: Option<Value>,
        /// An error result in words (`claude_limits::claude_result_error`).
        error: Option<String>,
        /// Raw JSON result frame for usage-limit / OAuth / API-error classification.
        raw_frame: Value,
        /// Raw `result` string when present on the JSON frame.
        result_text: Option<String>,
    },
    /// The process ended; `error` says why when it ended without a result.
    Ended { error: Option<String> },
}

/// Reads one stdout line as a frame; lines that are not a frame a plain turn uses read as `None`.
///
/// Not read: a subagent's frames, `thinking_tokens`.
pub fn parse_frame(line: &str) -> Option<CliFrame> {
    let frame: Value = serde_json::from_str(line).ok()?;
    let text_of = |key: &str| frame.get(key).and_then(Value::as_str).map(str::to_owned);
    match frame.get("type").and_then(Value::as_str)? {
        "system" if frame.get("subtype").and_then(Value::as_str) == Some("init") => {
            Some(CliFrame::Init {
                session_id: text_of("session_id")?,
                model: text_of("model"),
                permission_mode: text_of("permissionMode"),
            })
        }
        "system" if frame.get("subtype").and_then(Value::as_str) == Some("compact_boundary") => {
            Some(CliFrame::CompactBoundary {
                is_subagent: crate::js::truthy(frame.get("parent_tool_use_id")),
            })
        }
        "stream_event" => {
            // A subagent's narration is dropped.
            if crate::js::truthy(frame.get("parent_tool_use_id")) {
                return None;
            }
            Some(CliFrame::Stream {
                event: frame.get("event").cloned().unwrap_or_else(|| json!({})),
            })
        }
        "assistant" => {
            let message = frame.get("message");
            let content = message.and_then(|message| message.get("content"));
            let blocks = content
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let kind =
                |block: &Value, kind: &str| block.get("type").and_then(Value::as_str) == Some(kind);
            // firstText
            let text = match content {
                Some(Value::String(text)) => text.clone(),
                _ => blocks
                    .iter()
                    .filter(|block| kind(block, "text"))
                    .filter_map(|block| block.get("text").and_then(Value::as_str))
                    .collect(),
            };
            let api_error = frame.get("is_api_error_message") == Some(&Value::Bool(true))
                || frame.get("error").is_some_and(Value::is_string);
            let usage = message
                .and_then(|message| message.get("usage"))
                .filter(|usage| usage.is_object())
                .cloned();
            let id = message
                .and_then(|message| message.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(CliFrame::Assistant {
                text,
                tools: blocks
                    .iter()
                    .filter(|block| kind(block, "tool_use"))
                    .cloned()
                    .collect(),
                usage,
                id,
                api_error,
                raw_frame: frame,
            })
        }
        // --replay-user-messages: a model call took a stdin message in; not a tool's result.
        "user" if frame.get("isReplay") == Some(&Value::Bool(true)) => None,
        "user" => Some(CliFrame::ToolResults {
            content: frame
                .pointer("/message/content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        }),
        "rate_limit_event" => Some(CliFrame::RateLimit {
            info: frame.get("rate_limit_info").cloned().unwrap_or(Value::Null),
        }),
        "tool_progress" => Some(CliFrame::ToolProgress),
        // A synthetic task-notification completion is not the submitted turn's result.
        "result"
            if frame.pointer("/origin/kind").and_then(Value::as_str)
                == Some("task-notification") =>
        {
            None
        }
        "result" => {
            let is_error = frame.get("is_error") == Some(&Value::Bool(true));
            let subtype = text_of("subtype").filter(|subtype| subtype != "success");
            let stop_reason = if is_error {
                text_of("terminal_reason")
                    .or(subtype)
                    .or_else(|| text_of("stop_reason"))
            } else {
                text_of("stop_reason").or_else(|| text_of("terminal_reason"))
            };
            let cost = frame.get("total_cost_usd").and_then(Value::as_f64);
            let usage = frame
                .get("usage")
                .filter(|usage| usage.is_object())
                .cloned();
            let model_usage = frame.get("modelUsage").cloned();
            let error = is_error.then(|| crate::claude_limits::claude_result_error(&frame));
            let result_text = text_of("result");
            Some(CliFrame::Result {
                is_error,
                // An error result's stop_reason says nothing; its terminal_reason or subtype does.
                stop_reason,
                cost,
                usage,
                model_usage,
                error,
                raw_frame: frame,
                result_text,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The four frames the fixture CLI printed for one turn (recorded from `server/testing/fake-claude-cli.ts`).
    #[test]
    fn reads_the_recorded_fixture_frames() {
        let init = parse_frame(
            r#"{"type":"system","subtype":"init","session_id":"S","model":"claude-sonnet-5","permissionMode":"bypassPermissions","tools":["Bash"]}"#,
        );
        assert_eq!(
            init,
            Some(CliFrame::Init {
                session_id: "S".into(),
                model: Some("claude-sonnet-5".into()),
                permission_mode: Some("bypassPermissions".into()),
            })
        );
        let assistant = parse_frame(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hello from fake claude"},{"type":"tool_use","id":"tu-1","name":"Bash","input":{"command":"echo hi"}}],"usage":{"input_tokens":10,"cache_read_input_tokens":2,"output_tokens":5}}}"#,
        );
        let Some(CliFrame::Assistant {
            text,
            tools,
            usage,
            id,
            api_error,
            ..
        }) = assistant
        else {
            panic!("assistant frame")
        };
        assert_eq!(text, "hello from fake claude");
        assert_eq!(tools.len(), 1);
        assert_eq!(usage.unwrap()["input_tokens"], json!(10));
        assert_eq!((id, api_error), (None, false));
        let results = parse_frame(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu-1","is_error":false,"content":[{"type":"text","text":"hi"}]}]}}"#,
        );
        assert!(matches!(results, Some(CliFrame::ToolResults { content }) if content.len() == 1));
        let result = parse_frame(
            r#"{"type":"result","is_error":false,"stop_reason":"end_turn","total_cost_usd":0.01,"usage":{"input_tokens":10,"cache_read_input_tokens":2,"output_tokens":5}}"#,
        );
        assert!(
            matches!(result, Some(CliFrame::Result { is_error: false, cost: Some(c), .. }) if c == 0.01)
        );
        assert_eq!(parse_frame("not json"), None);
        assert_eq!(
            parse_frame(r#"{"type":"stream_event"}"#),
            Some(CliFrame::Stream { event: json!({}) })
        );
    }

    /// Frames of a streamed and of a failed reply, as the fixture's stream script prints them.
    #[test]
    fn reads_streamed_pieces_and_a_failed_call() {
        let piece = |delta: &str| {
            parse_frame(&format!(
                r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{delta}}},"parent_tool_use_id":null,"session_id":"S"}}"#
            ))
        };
        assert_eq!(
            piece(r#"{"type":"text_delta","text":"Hel"}"#),
            Some(CliFrame::Stream {
                event: json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "Hel" } })
            })
        );
        // A subagent's words are not the chat's.
        assert_eq!(
            parse_frame(
                r#"{"type":"stream_event","parent_tool_use_id":"tu-1","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"noise"}}}"#
            ),
            None
        );
        let failed_raw = r#"{"type":"assistant","message":{"id":"msg-1","model":"<synthetic>","stop_reason":"stop_sequence","content":[{"type":"text","text":"API Error: "},{"type":"text","text":"overloaded"}]},"error":"unknown","is_api_error_message":true}"#;
        let failed = parse_frame(failed_raw);
        assert_eq!(
            failed,
            Some(CliFrame::Assistant {
                text: "API Error: overloaded".into(),
                tools: Vec::new(),
                usage: None,
                id: Some("msg-1".into()),
                api_error: true,
                raw_frame: serde_json::from_str(failed_raw).unwrap(),
            })
        );
        let result = parse_frame(
            r#"{"type":"result","subtype":"success","is_error":true,"stop_reason":"stop_sequence","terminal_reason":"api_error","result":"API Error: overloaded"}"#,
        );
        assert!(matches!(
            result,
            Some(CliFrame::Result {
                is_error: true,
                stop_reason: Some(reason),
                cost: None,
                error: Some(error),
                result_text: Some(raw_text),
                ..
            }) if reason == "api_error"
                && error == "Claude is overloaded right now. This is usually temporary, so try again in a few minutes."
                && raw_text == "API Error: overloaded"
        ));
        let words = |frame: &str| match parse_frame(frame) {
            Some(CliFrame::Result { error, .. }) => error,
            _ => None,
        };
        assert_eq!(
            words(
                r#"{"type":"result","is_error":true,"errors":["one"," ","two"],"result":"said"}"#
            )
            .as_deref(),
            Some("one; two")
        );
        assert_eq!(
            words(r#"{"type":"result","is_error":true,"subtype":"error_during_execution","terminal_reason":"api_error"}"#).as_deref(),
            Some("Claude ended the turn with an error (error_during_execution).")
        );
        assert_eq!(
            words(r#"{"type":"result","is_error":true,"subtype":"success","result":"  "}"#)
                .as_deref(),
            Some("Claude ended the turn with an error (unknown).")
        );
        assert_eq!(
            words(r#"{"type":"result","is_error":false,"result":"fine"}"#),
            None
        );
        assert_eq!(
            parse_frame(r#"{"type":"user","isReplay":true,"message":{"content":[]}}"#),
            None
        );
        assert_eq!(
            parse_frame(r#"{"type":"result","origin":{"kind":"task-notification"}}"#),
            None
        );
        assert_eq!(
            parse_frame(
                r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"seven_day","resetsAt":1800000000,"isUsingOverage":false}}"#
            ),
            Some(CliFrame::RateLimit {
                info: json!({
                    "status": "rejected",
                    "rateLimitType": "seven_day",
                    "resetsAt": 1800000000,
                    "isUsingOverage": false
                })
            })
        );
        assert_eq!(
            parse_frame(r#"{"type":"rate_limit_event"}"#),
            Some(CliFrame::RateLimit { info: Value::Null })
        );
        assert_eq!(
            parse_frame(
                r#"{"type":"tool_progress","tool_use_id":"tu-1-hb-0","tool_name":"Bash","elapsed_time_seconds":30,"heartbeat":true}"#
            ),
            Some(CliFrame::ToolProgress)
        );
    }
}
