//! The zod schemas of `server/webhooks.ts:107-192`, as zod v4 reads them.
//!
//! A refused request says only the first issue zod finds (`schemaIssue`, `server/schema.ts:12-17`):
//! the fields are read in the schema's order, and the first one that fails says why, with its path
//! joined by dots. A saved file is read the same way, and what it keeps is zod's output: the
//! schema's keys in the schema's order, unknown keys dropped.

use serde_json::{Map, Value};

use crate::js::{self, Obj};
use crate::js_text::number_value;

/// `MAX_PENDING_RUNS_LIMIT` (`server/webhooks.ts:106`).
pub const MAX_PENDING_RUNS_LIMIT: f64 = 50.0;
/// `PAYLOAD_FILTER_MAX_FIELDS` (`server/webhooks.ts:112`).
pub const PAYLOAD_FILTER_MAX_FIELDS: usize = 10;
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;

/// One zod issue: where, and what zod says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    path: Vec<String>,
    message: String,
}

impl Issue {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            path: Vec::new(),
            message: message.into(),
        }
    }

    pub(crate) fn at(mut self, step: &str) -> Self {
        self.path.insert(0, step.to_owned());
        self
    }

    /// `schemaIssue`: `path.join(".") + " " + message`, or the message alone.
    pub fn text(&self) -> String {
        if self.path.is_empty() {
            self.message.clone()
        } else {
            format!("{} {}", self.path.join("."), self.message)
        }
    }
}

/// zod's name for what it was given.
pub(crate) fn received(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

pub(crate) fn expected(what: &str, value: Option<&Value>) -> Issue {
    Issue::new(format!(
        "Invalid input: expected {what}, received {}",
        received(value)
    ))
}

pub(crate) fn string(value: Option<&Value>) -> Result<&str, Issue> {
    match value {
        Some(Value::String(text)) => Ok(text),
        other => Err(expected("string", other)),
    }
}

pub(crate) fn string_min1(value: Option<&Value>) -> Result<&str, Issue> {
    let text = string(value)?;
    if text.is_empty() {
        return Err(Issue::new(
            "Too small: expected string to have >=1 characters",
        ));
    }
    Ok(text)
}

pub(crate) fn string_max(value: Option<&Value>, max: usize) -> Result<&str, Issue> {
    let text = string(value)?;
    if js::utf16_len(text) > max {
        return Err(Issue::new(format!(
            "Too big: expected string to have <={max} characters"
        )));
    }
    Ok(text)
}

pub(crate) fn boolean(value: Option<&Value>) -> Result<bool, Issue> {
    match value {
        Some(Value::Bool(flag)) => Ok(*flag),
        other => Err(expected("boolean", other)),
    }
}

pub(crate) fn one_of<'a>(value: Option<&'a Value>, options: &[&str]) -> Result<&'a str, Issue> {
    match value {
        Some(Value::String(text)) if options.contains(&text.as_str()) => Ok(text),
        _ => Err(Issue::new(format!(
            "Invalid option: expected one of {}",
            options
                .iter()
                .map(|option| format!("\"{option}\""))
                .collect::<Vec<_>>()
                .join("|")
        ))),
    }
}

pub(crate) fn number(value: Option<&Value>) -> Result<f64, Issue> {
    match value {
        Some(Value::Number(n)) => n.as_f64().ok_or_else(|| expected("number", value)),
        other => Err(expected("number", other)),
    }
}

/// `z.number().finite().nonnegative()`.
pub(crate) fn time(value: Option<&Value>) -> Result<f64, Issue> {
    let n = number(value)?;
    if n < 0.0 {
        return Err(Issue::new("Too small: expected number to be >=0"));
    }
    Ok(n)
}

/// `z.number().int()`, then `min` and `max` when given.
pub(crate) fn int(value: Option<&Value>, min: Option<f64>, max: Option<f64>) -> Result<f64, Issue> {
    let n = number(value)?;
    if n.fract() != 0.0 {
        return Err(Issue::new("Invalid input: expected int, received number"));
    }
    if n > MAX_SAFE {
        return Err(Issue::new("Too big: expected int to be <=9007199254740991"));
    }
    if n < -MAX_SAFE {
        return Err(Issue::new(
            "Too small: expected int to be >=-9007199254740991",
        ));
    }
    if let Some(min) = min
        && n < min
    {
        return Err(Issue::new(format!(
            "Too small: expected number to be >={}",
            crate::js_text::number_string(min)
        )));
    }
    if let Some(max) = max
        && n > max
    {
        return Err(Issue::new(format!(
            "Too big: expected number to be <={}",
            crate::js_text::number_string(max)
        )));
    }
    Ok(n)
}

/// `maxPendingRunsSchema`: `z.number().int().min(1).max(50)`.
fn max_pending_runs(value: Option<&Value>) -> Result<f64, Issue> {
    int(value, Some(1.0), Some(MAX_PENDING_RUNS_LIMIT))
}

/// `eventTypesSchema` without its `.optional()`: `z.array(z.string()).max(20)`.
fn event_types(value: Option<&Value>) -> Result<Vec<String>, Issue> {
    let Some(Value::Array(items)) = value else {
        return Err(expected("array", value));
    };
    if items.len() > 20 {
        return Err(Issue::new("Too big: expected array to have <=20 items"));
    }
    items
        .iter()
        .enumerate()
        .map(|(at, item)| {
            string(Some(item))
                .map(str::to_owned)
                .map_err(|issue| issue.at(&at.to_string()))
        })
        .collect()
}

/// `payloadFilterSchema`: a record of strings up to 200 characters each way, at most ten fields.
/// The fields come back in the order a JavaScript object keeps them.
fn payload_filter(value: Option<&Value>) -> Result<Vec<(String, String)>, Issue> {
    let Some(Value::Object(map)) = value else {
        return Err(expected("record", value));
    };
    let mut fields = Vec::new();
    for key in auth_rs::js::object_keys(map) {
        if key == "__proto__" {
            continue;
        }
        if js::utf16_len(key) > 200 {
            return Err(Issue::new("Invalid key in record").at(key));
        }
        let text = string_max(map.get(key), 200).map_err(|issue| issue.at(key))?;
        fields.push((key.to_owned(), text.to_owned()));
    }
    if fields.len() > PAYLOAD_FILTER_MAX_FIELDS {
        return Err(Issue::new(format!(
            "A payload filter takes at most {PAYLOAD_FILTER_MAX_FIELDS} fields"
        )));
    }
    Ok(fields)
}

/// A JavaScript object made of `fields` in order (`Object.fromEntries`): a later field of the same
/// name takes the earlier one's place, and index-like names come first.
pub fn js_object(fields: impl IntoIterator<Item = (String, Value)>) -> Obj {
    let mut built = Obj::new();
    for (key, value) in fields {
        built.insert(key, value);
    }
    let order: Vec<String> = auth_rs::js::object_keys(&built)
        .into_iter()
        .map(str::to_owned)
        .collect();
    order
        .into_iter()
        .filter_map(|key| built.get(&key).cloned().map(|value| (key, value)))
        .collect()
}

/// What `triggerInputSchema` (or its `.partial()`) gives back: each field as sent, when it was.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TriggerInput {
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub bot_id: Option<String>,
    pub run_on: Option<String>,
    pub delivery: Option<String>,
    /// `Some(None)`: sent as `null`.
    pub group_id: Option<Option<String>>,
    pub enabled: Option<bool>,
    pub verification_pending: Option<bool>,
    pub event_types: Option<Vec<String>>,
    pub payload_filter: Option<Option<Vec<(String, String)>>>,
    pub max_pending_runs: Option<Option<f64>>,
    pub same_conversation: Option<bool>,
}

/// `triggerInputSchema.safeParse(value)` (`partial`: `triggerPatchSchema`), as `schemaIssue` words
/// the first issue.
pub fn parse_trigger(value: &Value, partial: bool) -> Result<TriggerInput, String> {
    parse_trigger_issue(value, partial).map_err(|issue| issue.text())
}

fn parse_trigger_issue(value: &Value, partial: bool) -> Result<TriggerInput, Issue> {
    let Value::Object(body) = value else {
        return Err(expected("object", Some(value)));
    };
    let field = |key: &str| body.get(key);
    let mut input = TriggerInput::default();
    // `name`, `prompt` and `botId` are required unless this is a patch.
    for (key, slot) in [
        ("name", &mut input.name),
        ("prompt", &mut input.prompt),
        ("botId", &mut input.bot_id),
    ] {
        match field(key) {
            None if partial => {}
            value => *slot = Some(string(value).map_err(|issue| issue.at(key))?.to_owned()),
        }
    }
    if let Some(value) = field("runOn") {
        input.run_on = Some(
            one_of(Some(value), &["maus", "cloud"])
                .map_err(|issue| issue.at("runOn"))?
                .to_owned(),
        );
    }
    if let Some(value) = field("delivery") {
        input.delivery = Some(
            one_of(Some(value), &["run", "post"])
                .map_err(|issue| issue.at("delivery"))?
                .to_owned(),
        );
    }
    if let Some(value) = field("groupId") {
        input.group_id = Some(match value {
            Value::Null => None,
            other => Some(
                string_min1(Some(other))
                    .map_err(|issue| issue.at("groupId"))?
                    .to_owned(),
            ),
        });
    }
    if let Some(value) = field("enabled") {
        input.enabled = Some(boolean(Some(value)).map_err(|issue| issue.at("enabled"))?);
    }
    if let Some(value) = field("verificationPending") {
        input.verification_pending =
            Some(boolean(Some(value)).map_err(|issue| issue.at("verificationPending"))?);
    }
    if let Some(value) = field("eventTypes") {
        input.event_types = Some(event_types(Some(value)).map_err(|issue| issue.at("eventTypes"))?);
    }
    if let Some(value) = field("payloadFilter") {
        input.payload_filter = Some(match value {
            Value::Null => None,
            other => Some(payload_filter(Some(other)).map_err(|issue| issue.at("payloadFilter"))?),
        });
    }
    if let Some(value) = field("maxPendingRuns") {
        input.max_pending_runs = Some(match value {
            Value::Null => None,
            other => {
                Some(max_pending_runs(Some(other)).map_err(|issue| issue.at("maxPendingRuns"))?)
            }
        });
    }
    if let Some(value) = field("sameConversation") {
        input.same_conversation =
            Some(boolean(Some(value)).map_err(|issue| issue.at("sameConversation"))?);
    }
    Ok(input)
}

// ---- the saved file --------------------------------------------------------------------------

/// Reads one object of a saved file: each field through its schema, in the schema's order.
pub(crate) struct Reader<'a> {
    from: &'a Obj,
    out: Obj,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(value: &'a Value) -> Option<Self> {
        Some(Self {
            from: value.as_object()?,
            out: Obj::new(),
        })
    }

    /// A required field.
    pub(crate) fn take(
        &mut self,
        key: &str,
        read: impl FnOnce(Option<&Value>) -> Option<Value>,
    ) -> Option<()> {
        let value = read(self.from.get(key))?;
        self.out.insert(key.to_owned(), value);
        Some(())
    }

    /// An `.optional()` field: absent stays absent.
    pub(crate) fn maybe(
        &mut self,
        key: &str,
        read: impl FnOnce(Option<&Value>) -> Option<Value>,
    ) -> Option<()> {
        if self.from.contains_key(key) {
            self.take(key, read)?;
        }
        Some(())
    }

    /// An `.optional().catch(undefined)` field: absent stays absent, a wrong value reads as `undefined`.
    pub(crate) fn caught(&mut self, key: &str, read: impl FnOnce(Option<&Value>) -> Option<Value>) {
        if self.from.contains_key(key) {
            let value = read(self.from.get(key)).unwrap_or_else(js::undefined);
            self.out.insert(key.to_owned(), value);
        }
    }

    pub(crate) fn done(self) -> Value {
        Value::Object(self.out)
    }
}

pub(crate) fn text(value: Option<&Value>) -> Option<Value> {
    string(value)
        .ok()
        .map(|text| Value::String(text.to_owned()))
}

pub(crate) fn text_min1(value: Option<&Value>) -> Option<Value> {
    string_min1(value)
        .ok()
        .map(|text| Value::String(text.to_owned()))
}

pub(crate) fn flag(value: Option<&Value>) -> Option<Value> {
    boolean(value).ok().map(Value::Bool)
}

pub(crate) fn moment(value: Option<&Value>) -> Option<Value> {
    time(value).ok().map(number_value)
}

pub(crate) fn options(list: &'static [&'static str]) -> impl Fn(Option<&Value>) -> Option<Value> {
    move |value| {
        one_of(value, list)
            .ok()
            .map(|text| Value::String(text.to_owned()))
    }
}

fn event_types_value(value: Option<&Value>) -> Option<Value> {
    event_types(value)
        .ok()
        .map(|types| Value::Array(types.into_iter().map(Value::String).collect()))
}

fn payload_filter_value(value: Option<&Value>) -> Option<Value> {
    payload_filter(value).ok().map(|fields| {
        Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, Value::String(value)))
                .collect::<Map<_, _>>(),
        )
    })
}

fn secret_hash(value: Option<&Value>) -> Option<Value> {
    let text = string(value).ok()?;
    (text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| Value::String(text.to_owned()))
}

fn verification_sample(value: Option<&Value>) -> Option<Value> {
    let mut read = Reader::new(value?)?;
    read.take("receivedAt", moment)?;
    read.maybe("eventName", text)?;
    read.maybe("contentType", text)?;
    read.take("preview", text)?;
    Some(read.done())
}

/// `storedWebhookSchema` (`server/webhooks.ts:136-164`).
pub fn stored_webhook(value: &Value) -> Option<Value> {
    let mut read = Reader::new(value)?;
    read.take("id", text_min1)?;
    read.take("endpointId", text_min1)?;
    read.take("name", text)?;
    read.take("prompt", text)?;
    read.take("botId", text_min1)?;
    read.take("runOn", options(&["maus", "cloud"]))?;
    read.maybe("delivery", options(&["run", "post"]))?;
    read.maybe("groupId", text_min1)?;
    read.take("enabled", flag)?;
    read.take("createdAt", moment)?;
    read.take("updatedAt", moment)?;
    read.maybe("lastReceivedAt", moment)?;
    read.maybe("lastRunId", text)?;
    read.maybe("resultsThreadId", text_min1)?;
    read.take("deliveryCount", |value| {
        int(value, Some(0.0), None).ok().map(number_value)
    })?;
    read.maybe("verificationPending", flag)?;
    read.maybe("verifiedAt", moment)?;
    read.maybe("verificationSample", verification_sample)?;
    read.maybe("eventTypes", event_types_value)?;
    read.caught("payloadFilter", payload_filter_value);
    read.caught("maxPendingRuns", |value| {
        max_pending_runs(value).ok().map(number_value)
    });
    read.caught("sameConversation", flag);
    read.take("secretHash", secret_hash)?;
    read.maybe("sealedSecret", text_min1)?;
    Some(read.done())
}

/// `deliveryReceiptSchema`.
fn delivery_receipt(value: &Value) -> Option<Value> {
    let mut read = Reader::new(value)?;
    read.take("key", text_min1)?;
    read.take("runId", text_min1)?;
    read.maybe("threadId", text_min1)?;
    read.take("at", moment)?;
    Some(read.done())
}

/// `webhookAttemptSchema`.
fn attempt(value: &Value) -> Option<Value> {
    let mut read = Reader::new(value)?;
    read.take("id", text_min1)?;
    read.take("webhookId", text_min1)?;
    read.take("receivedAt", moment)?;
    read.take(
        "outcome",
        options(&["accepted", "captured", "duplicate", "ignored", "rejected"]),
    )?;
    read.take("statusCode", |value| {
        int(value, Some(100.0), Some(599.0)).ok().map(number_value)
    })?;
    for key in [
        "eventName",
        "preview",
        "deliveryId",
        "runId",
        "threadId",
        "reason",
    ] {
        read.maybe(key, text)?;
    }
    Some(read.done())
}

/// `deletedWebhookSchema`.
fn deleted(value: &Value) -> Option<Value> {
    let mut read = Reader::new(value)?;
    read.take("at", moment)?;
    read.take("webhook", |value| value.and_then(stored_webhook))?;
    Some(read.done())
}

pub(crate) fn list(
    value: Option<&Value>,
    item: impl Fn(&Value) -> Option<Value>,
) -> Option<Vec<Value>> {
    value?.as_array()?.iter().map(item).collect()
}

/// `webhookFileSchema` (`server/webhooks.ts:185-192`), read.
#[derive(Debug, Clone, Default)]
pub struct WebhookFile {
    pub webhooks: Vec<Obj>,
    pub deliveries: Vec<Obj>,
    pub attempts: Vec<Obj>,
    /// `{ at, webhook }`.
    pub deleted: Vec<Obj>,
}

fn objects(values: Vec<Value>) -> Vec<Obj> {
    values.into_iter().map(js::obj).collect()
}

/// `webhookFileSchema.safeParse(value)`: none when the file does not fit it.
pub fn webhook_file(value: &Value) -> Option<WebhookFile> {
    let file = value.as_object()?;
    if number(file.get("version")).ok()? != 1.0 {
        return None;
    }
    let webhooks = list(file.get("webhooks"), stored_webhook)?;
    let deliveries = list(file.get("deliveries"), delivery_receipt)?;
    let attempts = match file.get("attempts") {
        None => Vec::new(),
        some => list(some, attempt)?,
    };
    let deleted = match file.get("deleted") {
        None => Vec::new(),
        some => list(some, deleted)?,
    };
    Some(WebhookFile {
        webhooks: objects(webhooks),
        deliveries: objects(deliveries),
        attempts: objects(attempts),
        deleted: objects(deleted),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn issue(value: Value) -> String {
        parse_trigger(&value, false).unwrap_err()
    }

    #[test]
    fn first_issue_in_shape_order() {
        assert_eq!(
            issue(json!({})),
            "name Invalid input: expected string, received undefined"
        );
        assert_eq!(
            issue(json!(null)),
            "Invalid input: expected object, received null"
        );
        assert_eq!(
            issue(json!({ "name": "a", "prompt": "p", "botId": "b", "runOn": 5 })),
            "runOn Invalid option: expected one of \"maus\"|\"cloud\""
        );
        assert_eq!(
            issue(json!({ "name": "a", "prompt": "p", "botId": "b", "eventTypes": [1] })),
            "eventTypes.0 Invalid input: expected string, received number"
        );
        assert_eq!(
            issue(json!({ "name": "a", "prompt": "p", "botId": "b", "maxPendingRuns": 1e16 })),
            "maxPendingRuns Too big: expected int to be <=9007199254740991"
        );
        assert_eq!(
            issue(json!({ "name": "a", "prompt": "p", "botId": "b", "maxPendingRuns": -0.0 })),
            "maxPendingRuns Too small: expected number to be >=1"
        );
    }

    #[test]
    fn records_read_in_javascript_order() {
        let input = parse_trigger(
            &json!({ "name": "a", "prompt": "p", "botId": "b", "payloadFilter": { "b": "1", "2": "x", "1": "y" } }),
            false,
        )
        .unwrap();
        assert_eq!(
            input.payload_filter,
            Some(Some(vec![
                ("1".to_owned(), "y".to_owned()),
                ("2".to_owned(), "x".to_owned()),
                ("b".to_owned(), "1".to_owned()),
            ]))
        );
    }

    #[test]
    fn a_saved_webhook_keeps_schema_order_and_catches() {
        let stored = stored_webhook(&json!({
            "secretHash": "a".repeat(64), "deliveryCount": 0, "updatedAt": 2, "createdAt": 1,
            "enabled": true, "runOn": "maus", "botId": "b", "prompt": "", "name": "n",
            "endpointId": "wh_x", "id": "i", "maxPendingRuns": 99, "extra": 1
        }))
        .unwrap();
        let keys: Vec<&str> = stored
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "id",
                "endpointId",
                "name",
                "prompt",
                "botId",
                "runOn",
                "enabled",
                "createdAt",
                "updatedAt",
                "deliveryCount",
                "maxPendingRuns",
                "secretHash"
            ]
        );
        assert!(js::is_undefined(&stored["maxPendingRuns"]));
        assert!(stored_webhook(&json!({ "id": "" })).is_none());
    }
}
