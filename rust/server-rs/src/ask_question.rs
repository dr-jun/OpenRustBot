//! Port of `packages/phone-protocol/src/ask-question.ts`, `packages/phone-protocol/src/tool-scope.ts`,
//! `packages/phone-protocol/src/live-approval.ts` (`liveCardKind`), `server/tool-summary.ts`
//! (`askInputSummary`), and `server/reply-habits.ts` (`REFUSED_NEXT_STEP`).
//!
//! Shared between the pure-Rust `omb-permission-proxy` MCP server (`ogb`) and the server-side
//! question card / `/respond` flow.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde_json::{Map, Value};

use crate::js::{Obj, get, get_str, slice_utf16, stringify, trim, truthy, utf16_len};
use crate::redact::redact_secrets_in_text;

pub const ASK_USER_QUESTION_TOOL: &str = "AskUserQuestion";
pub const ASK_USER_TOOL: &str = "ask_user";
pub const QUESTION_DISMISS_MESSAGE: &str =
    "The user closed this question without answering. Use your best judgment and continue.";
pub const REFUSED_NEXT_STEP: &str = " Tell the person in one line what you did not do, offer the simplest other way (for a file: drag it into the chat or paste its text), and say what you will deliver once you have it.";

pub const MAX_QUESTIONS: usize = 6;
pub const MAX_OPTIONS: usize = 12;
pub const MAX_QUESTION_TEXT: usize = 8_000;
const MAX_LABEL: usize = 120;
const MAX_DESCRIPTION: usize = 400;
pub const MAX_CHOICES: usize = 5;
const COMMAND_SUMMARY_MAX: usize = 200;

pub const ANSWER_PREAMBLE: &str = "The user answered your questions.";
const JSON_ANSWERS_PREFIX: &str = "The user answered your questions.\n\nAnswers (JSON):\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskQuestionOption {
    pub label: String,
    pub description: Option<String>,
}

impl AskQuestionOption {
    pub fn to_value(&self) -> Value {
        let mut map = Obj::new();
        map.insert("label".to_owned(), Value::String(self.label.clone()));
        if let Some(desc) = &self.description {
            map.insert("description".to_owned(), Value::String(desc.clone()));
        }
        Value::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskQuestion {
    pub question: String,
    pub header: Option<String>,
    pub multi_select: bool,
    pub options: Vec<AskQuestionOption>,
    pub custom_false: bool,
}

impl AskQuestion {
    pub fn to_value(&self) -> Value {
        let mut map = Obj::new();
        map.insert("question".to_owned(), Value::String(self.question.clone()));
        if let Some(header) = &self.header {
            map.insert("header".to_owned(), Value::String(header.clone()));
        }
        if self.multi_select {
            map.insert("multiSelect".to_owned(), Value::Bool(true));
        }
        map.insert(
            "options".to_owned(),
            Value::Array(
                self.options
                    .iter()
                    .map(AskQuestionOption::to_value)
                    .collect(),
            ),
        );
        if self.custom_false && !self.options.is_empty() {
            map.insert("custom".to_owned(), Value::Bool(false));
        }
        Value::Object(map)
    }
}

fn bounded_text(value: Option<&Value>, limit: usize) -> Option<String> {
    let raw = value?.as_str()?;
    let trimmed = trim(raw);
    if trimmed.is_empty() {
        return None;
    }
    let cut = slice_utf16(trimmed, 0, limit);
    let cut_trimmed = trim(&cut);
    (!cut_trimmed.is_empty()).then(|| cut_trimmed.to_owned())
}

fn parse_option(value: &Value) -> Option<AskQuestionOption> {
    if value.is_string() {
        let label = bounded_text(Some(value), MAX_LABEL)?;
        return Some(AskQuestionOption {
            label,
            description: None,
        });
    }
    let obj = value.as_object()?;
    let label = bounded_text(obj.get("label"), MAX_LABEL)?;
    let description = bounded_text(obj.get("description"), MAX_DESCRIPTION);
    Some(AskQuestionOption { label, description })
}

fn parse_question(value: &Value) -> Option<AskQuestion> {
    let obj = value.as_object()?;
    let question = bounded_text(obj.get("question"), MAX_QUESTION_TEXT)?;
    let mut options = Vec::new();
    let mut seen = HashSet::new();
    if let Some(raw_options) = obj.get("options").and_then(Value::as_array) {
        for raw in raw_options {
            let Some(option) = parse_option(raw) else {
                continue;
            };
            if !seen.insert(option.label.clone()) {
                continue;
            }
            options.push(option);
            if options.len() == MAX_OPTIONS {
                break;
            }
        }
    }
    let header = bounded_text(obj.get("header"), MAX_LABEL);
    let multi_select = obj.get("multiSelect") == Some(&Value::Bool(true));
    let custom_false = obj.get("custom") == Some(&Value::Bool(false)) && !options.is_empty();
    Some(AskQuestion {
        question,
        header,
        multi_select,
        options,
        custom_false,
    })
}

/// `parseAskQuestions` (`packages/phone-protocol/src/ask-question.ts:117-127`).
pub fn parse_ask_questions(input: &Value) -> Option<Vec<AskQuestion>> {
    let raw_questions = input.as_object()?.get("questions")?.as_array()?;
    let mut questions = Vec::new();
    for raw in raw_questions {
        let Some(question) = parse_question(raw) else {
            continue;
        };
        questions.push(question);
        if questions.len() == MAX_QUESTIONS {
            break;
        }
    }
    (!questions.is_empty()).then_some(questions)
}

/// `askQuestionSummary` (`packages/phone-protocol/src/ask-question.ts:140-144`).
pub fn ask_question_summary(questions: &[AskQuestion]) -> String {
    let first = questions.first().map_or("", |q| q.question.as_str());
    let rest = questions.len().saturating_sub(1);
    if rest > 0 {
        format!(
            "{first} (+{rest} more question{})",
            if rest > 1 { "s" } else { "" }
        )
    } else {
        first.to_owned()
    }
}

/// `parseChoices` (`packages/phone-protocol/src/ask-question.ts:154-166`).
pub fn parse_choices(input: Option<&Value>, limit: usize) -> Option<Vec<String>> {
    let items = input?.as_array()?;
    let mut choices = Vec::new();
    let mut seen = HashSet::new();
    for raw in items {
        let label = if raw.is_string() {
            bounded_text(Some(raw), MAX_LABEL)
        } else if let Some(obj) = raw.as_object() {
            bounded_text(obj.get("label"), MAX_LABEL)
        } else {
            None
        };
        let Some(label) = label else {
            continue;
        };
        if !seen.insert(label.clone()) {
            continue;
        }
        choices.push(label);
        if choices.len() == limit {
            break;
        }
    }
    (!choices.is_empty()).then_some(choices)
}

/// `questionChoices` (`packages/phone-protocol/src/ask-question.ts:170-175`).
pub fn question_choices(questions: &[AskQuestion]) -> Option<Vec<String>> {
    if questions.len() != 1 {
        return None;
    }
    let only = &questions[0];
    if only.multi_select || only.options.len() < 2 {
        return None;
    }
    Some(only.options.iter().map(|opt| opt.label.clone()).collect())
}

/// `isPersistentQuestionCard` (`packages/phone-protocol/src/ask-question.ts:45-60`).
pub fn is_persistent_question_card(card: Option<&Obj>) -> bool {
    let Some(card) = card else {
        return false;
    };
    if get_str(card, "requestType") == Some("question") || truthy(get(card, "questionRequest")) {
        return true;
    }
    !truthy(get(card, "requestType"))
        && !truthy(get(card, "tool"))
        && !truthy(get(card, "routineRequest"))
        && !truthy(get(card, "skillRequest"))
        && !truthy(get(card, "profileRequest"))
        && !truthy(get(card, "modelRequest"))
        && !truthy(get(card, "teamSetupRequest"))
}

/// `shouldSettleRequestCard` (`packages/phone-protocol/src/ask-question.ts:63-65`).
pub fn should_settle_request_card(card: Option<&Obj>, source: &str) -> bool {
    !is_persistent_question_card(card) || source == "user"
}

/// `liveCardKind` (`packages/phone-protocol/src/live-approval.ts:14-20`).
pub fn live_card_kind(card: Option<&Obj>) -> Option<&'static str> {
    let card = card?;
    if !truthy(get(card, "requestId"))
        || truthy(get(card, "answered"))
        || truthy(get(card, "dismissed"))
        || truthy(get(card, "expired"))
    {
        return None;
    }
    if truthy(get(card, "skillRequest"))
        || truthy(get(card, "routineRequest"))
        || truthy(get(card, "profileRequest"))
        || truthy(get(card, "modelRequest"))
        || truthy(get(card, "teamSetupRequest"))
        || truthy(get(card, "mcpRequest"))
        || truthy(get(card, "quotaSwitch"))
        || truthy(get(card, "lendingLift"))
    {
        return Some("review");
    }
    Some(if truthy(get(card, "tool")) {
        "approval"
    } else {
        "question"
    })
}

fn qa_blocks_regex() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        FancyRegex::new(r"(?:\A|\n\n)Q: ([\s\S]+?)\nA: ([\s\S]*?)(?=\n\nQ: |\z)")
            .expect("constant Q/A block regex")
    })
}

/// `questionAnswersByQuestion` (`packages/phone-protocol/src/ask-question.ts:275-280`).
pub fn question_answers_by_question(
    message: &str,
    questions: &[AskQuestion],
) -> Map<String, Value> {
    let pairs: Vec<(&str, &AskQuestion)> =
        questions.iter().map(|q| (q.question.as_str(), q)).collect();
    question_answers_by_id(message, &pairs)
}

/// `questionAnswersById` (`packages/phone-protocol/src/ask-question.ts:354-400`).
pub fn question_answers_by_id(
    message: &str,
    questions: &[(&str, &AskQuestion)],
) -> Map<String, Value> {
    let mut answers = Map::new();
    let mut id_by_text: HashMap<&str, &str> = HashMap::new();
    let mut ambiguous: HashSet<&str> = HashSet::new();
    for &(id, question) in questions {
        if id_by_text.contains_key(question.question.as_str()) {
            ambiguous.insert(question.question.as_str());
            continue;
        }
        id_by_text.insert(question.question.as_str(), id);
    }
    if let Some(rest) = message.strip_prefix(JSON_ANSWERS_PREFIX) {
        let Ok(Value::Array(pairs)) = serde_json::from_str::<Value>(rest) else {
            return Map::new();
        };
        let valid = pairs.iter().all(|pair| {
            pair.as_array()
                .is_some_and(|items| items.len() == 2 && items.iter().all(Value::is_string))
        });
        if !valid {
            return Map::new();
        }
        for pair in pairs {
            let items = pair.as_array().expect("checked array");
            let asked = items[0].as_str().expect("checked string");
            let answer = items[1].as_str().expect("checked string");
            if let Some(&id) = id_by_text.get(asked)
                && !ambiguous.contains(asked)
                && !trim(answer).is_empty()
            {
                answers.insert(id.to_owned(), Value::String(answer.to_owned()));
            }
        }
        return answers;
    }

    let mut saw_block = false;
    for cap in qa_blocks_regex().captures_iter(message).flatten() {
        saw_block = true;
        let asked = cap.get(1).map_or("", |m| trim(m.as_str()));
        if ambiguous.contains(asked) {
            continue;
        }
        let answer = cap.get(2).map_or("", |m| trim(m.as_str()));
        if let Some(&id) = id_by_text.get(asked)
            && !answer.is_empty()
        {
            answers.insert(id.to_owned(), Value::String(answer.to_owned()));
        }
    }
    if !answers.is_empty() {
        return answers;
    }
    if saw_block {
        return Map::new();
    }
    if questions.len() == 1 {
        let flat = trim(message);
        if !flat.is_empty() {
            answers.insert(questions[0].0.to_owned(), Value::String(flat.to_owned()));
        }
    }
    answers
}

fn cut_redacted(text: &str, limit: usize) -> String {
    let redacted = redact_secrets_in_text(text);
    let trimmed = trim(&redacted);
    let cut = slice_utf16(trimmed, 0, limit);
    match cut.strip_suffix('\u{FFFD}') {
        Some(whole) if !trimmed.starts_with(&cut) => whole.to_owned(),
        _ => cut,
    }
}

/// `askInputSummary` (`server/tool-summary.ts:65-73`).
pub fn ask_input_summary(input: &Value) -> Option<String> {
    let fields = input.as_object()?;
    if let Some(question) = fields.get("question").and_then(Value::as_str) {
        return Some(cut_redacted(question, MAX_QUESTION_TEXT));
    }
    if let Some(command) = fields.get("command").and_then(Value::as_str) {
        return Some(cut_redacted(command, COMMAND_SUMMARY_MAX));
    }
    if let Some(url) = fields.get("url").and_then(Value::as_str) {
        return Some(cut_redacted(url, COMMAND_SUMMARY_MAX));
    }
    let text = stringify(&Value::Object(fields.clone()));
    (text != "{}").then(|| cut_redacted(&text, COMMAND_SUMMARY_MAX))
}

// ---- Tool scope (`packages/phone-protocol/src/tool-scope.ts`) ----

pub const INVALID_TOOL_SCOPE_ERROR: &str =
    "Tool selection must contain only valid allow and deny lists.";
const MAX_SELECTORS: usize = 256;
const MAX_SELECTOR_LENGTH: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolScope {
    pub allow: Option<Vec<String>>,
    pub deny: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolIdentity<'a> {
    Native { name: &'a str },
    Mcp { server: &'a str, name: &'a str },
}

fn server_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9_-]{0,31}$").expect("server name regex"))
}

fn has_control_char(text: &str) -> bool {
    text.chars().any(|c| matches!(c as u32, 0x00..=0x1f | 0x7f))
}

fn valid_tool_name(name: &str) -> bool {
    !trim(name).is_empty()
        && utf16_len(name) <= MAX_SELECTOR_LENGTH
        && !has_control_char(name)
        && !name.contains('*')
}

fn selector_identity(selector: &str) -> Option<ToolIdentity<'_>> {
    if utf16_len(selector) > MAX_SELECTOR_LENGTH || has_control_char(selector) {
        return None;
    }
    if let Some(name) = selector.strip_prefix("native:") {
        if name == "*" || valid_tool_name(name) {
            return Some(ToolIdentity::Native { name });
        }
    } else if let Some(rest) = selector.strip_prefix("mcp:") {
        let sep = rest.find(':')?;
        let server = &rest[..sep];
        let name = &rest[sep + 1..];
        if server_name_regex().is_match(server) && (name == "*" || valid_tool_name(name)) {
            return Some(ToolIdentity::Mcp { server, name });
        }
    }
    None
}

/// `parseToolScope` (`packages/phone-protocol/src/tool-scope.ts:45-63`).
pub fn parse_tool_scope(value: Option<&Value>) -> Result<Option<ToolScope>, &'static str> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(obj) = value.as_object() else {
        return Err(INVALID_TOOL_SCOPE_ERROR);
    };
    let mut allow = None;
    let mut deny = None;
    for (key, list_val) in obj {
        if key != "allow" && key != "deny" {
            return Err(INVALID_TOOL_SCOPE_ERROR);
        }
        let Some(items) = list_val.as_array() else {
            return Err(INVALID_TOOL_SCOPE_ERROR);
        };
        if items.len() > MAX_SELECTORS {
            return Err(INVALID_TOOL_SCOPE_ERROR);
        }
        let mut deduped = Vec::with_capacity(items.len());
        let mut seen = HashSet::new();
        for item in items {
            let Some(entry) = item.as_str() else {
                return Err(INVALID_TOOL_SCOPE_ERROR);
            };
            if selector_identity(entry).is_none() {
                return Err(INVALID_TOOL_SCOPE_ERROR);
            }
            if seen.insert(entry) {
                deduped.push(entry.to_owned());
            }
        }
        if key == "allow" {
            allow = Some(deduped);
        } else {
            deny = Some(deduped);
        }
    }
    Ok(Some(ToolScope { allow, deny }))
}

fn selector_matches(selector: &str, tool: &ToolIdentity<'_>) -> bool {
    let Some(selected) = selector_identity(selector) else {
        return false;
    };
    match (selected, tool) {
        (ToolIdentity::Native { name: sel }, ToolIdentity::Native { name }) => {
            sel == "*" || sel == *name
        }
        (
            ToolIdentity::Mcp {
                server: sel_srv,
                name: sel_name,
            },
            ToolIdentity::Mcp { server, name },
        ) => sel_srv == *server && (sel_name == "*" || sel_name == *name),
        _ => false,
    }
}

/// `allowsTool` for `ogb` / simple MCP and native identities (`tool-scope.ts:72-92`).
pub fn allows_simple_tool(scope: Option<&ToolScope>, tool: &ToolIdentity<'_>) -> bool {
    match tool {
        ToolIdentity::Native { name } => {
            if !valid_tool_name(name) {
                return false;
            }
        }
        ToolIdentity::Mcp { server, name } => {
            if !valid_tool_name(name) || !server_name_regex().is_match(server) {
                return false;
            }
        }
    }
    let allowed = match scope.and_then(|s| s.allow.as_ref()) {
        None => true,
        Some(list) => list.iter().any(|sel| selector_matches(sel, tool)),
    };
    let denied = scope
        .and_then(|s| s.deny.as_ref())
        .is_some_and(|list| list.iter().any(|sel| selector_matches(sel, tool)));
    allowed && !denied
}

/// Whether `OMB_PERMISSION_TOOL_SCOPE` allows `mcp:ogb:ask_user`.
pub fn parse_env_allow_question(raw_env: Option<&str>) -> Result<bool, &'static str> {
    let parsed_value = raw_env.map(|raw| serde_json::from_str::<Value>(raw).unwrap_or(Value::Null));
    let scope = parse_tool_scope(parsed_value.as_ref())?;
    Ok(allows_simple_tool(
        scope.as_ref(),
        &ToolIdentity::Mcp {
            server: "ogb",
            name: ASK_USER_TOOL,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::obj;
    use serde_json::json;

    #[test]
    fn parse_ask_questions_caps_dedups_and_preserves_shape() {
        let parsed = parse_ask_questions(&json!({
            "questions": [
                {
                    "question": "  Which color?  ",
                    "header": "Color",
                    "multiSelect": true,
                    "custom": false,
                    "options": [
                        "Red",
                        { "label": "Blue", "description": "Cool tone" },
                        { "label": "Red", "description": "Duplicate ignored" },
                        { "label": "   " }
                    ]
                },
                { "question": "   " }
            ]
        }))
        .expect("questions");
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0].to_value(),
            json!({
                "question": "Which color?",
                "header": "Color",
                "multiSelect": true,
                "options": [
                    { "label": "Red" },
                    { "label": "Blue", "description": "Cool tone" }
                ],
                "custom": false
            })
        );
        assert_eq!(ask_question_summary(&parsed), "Which color?");
        assert_eq!(question_choices(&parsed), None); // multiSelect -> None
    }

    #[test]
    fn question_answers_handles_json_qa_blocks_and_flat_single() {
        let qs = parse_ask_questions(&json!({
            "questions": [
                { "question": "Q1?", "options": ["A", "B"] },
                { "question": "Q2?", "options": ["C", "D"] }
            ]
        }))
        .unwrap();
        let qa = format!("{ANSWER_PREAMBLE}\n\nQ: Q1?\nA: A\n\nQ: Q2?\nA: line1\n\nline2");
        assert_eq!(
            Value::Object(question_answers_by_question(&qa, &qs)),
            json!({ "Q1?": "A", "Q2?": "line1\n\nline2" })
        );
        let json_msg = format!(
            "{JSON_ANSWERS_PREFIX}{}",
            serde_json::to_string(&json!([["Q1?", "A\nB"], ["Q2?", "   "]])).unwrap()
        );
        assert_eq!(
            Value::Object(question_answers_by_question(&json_msg, &qs)),
            json!({ "Q1?": "A\nB" })
        );
        // Flat text answers only a single question, never a multi-question set.
        assert_eq!(
            Value::Object(question_answers_by_question("plain", &qs)),
            json!({})
        );
        let one = &qs[..1];
        assert_eq!(
            Value::Object(question_answers_by_question("plain", one)),
            json!({ "Q1?": "plain" })
        );
        // Authoritative unmatched Q:/A: block returns empty instead of falling back to flat text.
        assert_eq!(
            Value::Object(question_answers_by_question("Q: Other?\nA: yes", one)),
            json!({})
        );
    }

    #[test]
    fn tool_scope_matches_permission_proxy_rules() {
        assert_eq!(parse_env_allow_question(None), Ok(true));
        assert_eq!(parse_env_allow_question(Some("{}")), Ok(true));
        assert_eq!(
            parse_env_allow_question(Some(r#"{"allow":["mcp:ogb:ask_user"]}"#)),
            Ok(true)
        );
        assert_eq!(
            parse_env_allow_question(Some(r#"{"allow":["mcp:ogb:*"]}"#)),
            Ok(true)
        );
        assert_eq!(
            parse_env_allow_question(Some(r#"{"allow":["native:*"]}"#)),
            Ok(false)
        );
        assert_eq!(
            parse_env_allow_question(Some(r#"{"deny":["mcp:ogb:ask_user"]}"#)),
            Ok(false)
        );
        assert_eq!(
            parse_env_allow_question(Some(
                r#"{"allow":["mcp:ogb:ask_user"],"deny":["mcp:ogb:*"]}"#
            )),
            Ok(false)
        );
        assert!(parse_env_allow_question(Some("")).is_err());
        assert!(parse_env_allow_question(Some("not-json")).is_err());
        assert!(parse_env_allow_question(Some("null")).is_err());
        assert!(parse_env_allow_question(Some(r#"{"extra":[]}"#)).is_err());
        assert!(parse_env_allow_question(Some(r#"{"allow":["bad"]}"#)).is_err());
    }

    #[test]
    fn persistent_question_card_and_settle_rules() {
        let q = obj(json!({ "requestId": "r1", "requestType": "question", "options": ["A"] }));
        assert!(is_persistent_question_card(Some(&q)));
        assert!(!should_settle_request_card(Some(&q), "system"));
        assert!(!should_settle_request_card(Some(&q), "timeout"));
        assert!(should_settle_request_card(Some(&q), "user"));
        assert_eq!(live_card_kind(Some(&q)), Some("question"));

        let perm = obj(json!({ "requestId": "r2", "requestType": "permission", "tool": "Bash" }));
        assert!(!is_persistent_question_card(Some(&perm)));
        assert!(should_settle_request_card(Some(&perm), "system"));
        assert_eq!(live_card_kind(Some(&perm)), Some("approval"));
    }

    #[test]
    fn ask_input_summary_redacts_before_cutting() {
        let summary = ask_input_summary(&json!({
            "question": "  Use sk-ant-secretvalue1234567890?  "
        }))
        .unwrap();
        assert!(summary.contains("«redacted "));
        assert!(!summary.contains("sk-ant-secretvalue1234567890"));
    }
}
