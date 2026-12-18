//! One stored message, and the form a conversation page carries it in (`server/host/message-pages.ts`).
//!
//! A row's `json` column is the whole message as `JSON.stringify` wrote it. A message nothing changes
//! is answered with that text exactly: parsing it and writing it again would re-format large and
//! fractional numbers, lose a lone surrogate and reorder nothing the original reorders, so the stored
//! text is the only form certain to equal the original's answer. Only a message this module changes
//! is serialized from its parsed value.

use serde::{Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::error::StorageError;
use crate::js::{js_truthy, utf16_len};

/// `TOOL_OUTPUT_PREVIEW`: how much of a tool step's output a page carries.
pub const TOOL_OUTPUT_PREVIEW: usize = 1_000;

#[derive(Debug, Clone)]
pub struct Message {
    /// The stored text, valid only while `changed` is false.
    raw: String,
    fields: Map<String, Value>,
    changed: bool,
}

impl Message {
    /// A row's `json` column. Anything but an object with a string `id` is not a message.
    pub fn from_stored(json: String) -> Result<Self, StorageError> {
        let fields = match serde_json::from_str::<Value>(&json) {
            Ok(Value::Object(fields)) => fields,
            Ok(_) => {
                return Err(StorageError::unsupported(
                    "a stored message is not a JSON object",
                ));
            }
            Err(error) => {
                return Err(StorageError::unsupported(format!(
                    "a stored message does not parse as this port reads JSON: {error}"
                )));
            }
        };
        if !fields.get("id").is_some_and(Value::is_string) {
            return Err(StorageError::unsupported(
                "a stored message has no string id",
            ));
        }
        Ok(Self {
            raw: json,
            fields,
            changed: false,
        })
    }

    /// A message built in Rust (a new line, a test row).
    pub fn from_fields(fields: Map<String, Value>) -> Result<Self, StorageError> {
        if !fields.get("id").is_some_and(Value::is_string) {
            return Err(StorageError::unsupported("a message needs a string id"));
        }
        Ok(Self {
            raw: String::new(),
            fields,
            changed: true,
        })
    }

    pub fn id(&self) -> &str {
        // Checked by both constructors.
        self.fields
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    pub fn fields(&self) -> &Map<String, Value> {
        &self.fields
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.fields.get(key)
    }

    pub fn str_field(&self, key: &str) -> Option<&str> {
        self.fields.get(key).and_then(Value::as_str)
    }

    /// `message.parentId === undefined`: a row stored before messages had parents.
    pub fn lacks_parent_id(&self) -> bool {
        !self.fields.contains_key("parentId")
    }

    /// The parent the active path follows: `cur.parentId ? byId.get(cur.parentId) : undefined`.
    pub fn parent_id(&self) -> Option<&str> {
        self.str_field("parentId").filter(|id| !id.is_empty())
    }

    /// `if (m.parentId === undefined) m.parentId = prev` (`server/thread-cache.ts` `load`): a row stored
    /// without a parent chains onto the row before it.
    pub fn chain_onto(&mut self, previous: Option<&str>) {
        if self.lacks_parent_id() {
            self.fields.insert(
                "parentId".to_string(),
                previous.map_or(Value::Null, |id| Value::String(id.to_string())),
            );
            self.changed = true;
        }
    }

    /// `JSON.stringify(message)`: what the `json` column of a new or updated row holds.
    pub fn to_stored_json(&self) -> Result<String, StorageError> {
        if !self.changed {
            return Ok(self.raw.clone());
        }
        serde_json::to_string(&self.fields).map_err(|error| {
            StorageError::unsupported(format!("a message did not serialize: {error}"))
        })
    }

    /// `pageMessage`: a screen frame without its image, and a plain tool step's long output cut to a
    /// preview marked `clipped`.
    pub fn into_page(mut self) -> Result<Self, StorageError> {
        // slimMessage
        let is_screen = self.str_field("kind") == Some("screen");
        if is_screen && self.fields.get("png").is_some_and(js_truthy) {
            self.fields.shift_remove("png");
            self.fields
                .insert("hasImage".to_string(), Value::Bool(true));
            self.changed = true;
        }

        let truthy =
            |fields: &Map<String, Value>, key: &str| fields.get(key).is_some_and(js_truthy);
        if !truthy(&self.fields, "tool")
            || self.str_field("kind") != Some("activity")
            || ["relay", "roomRequest", "comm", "threadRef"]
                .iter()
                .any(|key| truthy(&self.fields, key))
        {
            return Ok(self);
        }
        let preview = match self.fields.get("tool") {
            Some(Value::Object(tool)) => match tool.get("output") {
                None => return Ok(self),
                Some(Value::String(output)) if utf16_len(output) <= TOOL_OUTPUT_PREVIEW => {
                    return Ok(self);
                }
                Some(Value::String(output)) => tool_result_prefix(output, TOOL_OUTPUT_PREVIEW),
                // `output.length` and `output.slice` of anything but a string are not what a tool
                // step holds; the original's answer for such a row is not ported.
                Some(_) => {
                    return Err(StorageError::unsupported(
                        "a tool step's output is not a string",
                    ));
                }
            },
            // A truthy `tool` that is not an object has no `output`.
            _ => return Ok(self),
        };
        if let Some(Value::Object(tool)) = self.fields.get_mut("tool") {
            tool.insert("output".to_string(), Value::String(preview));
            tool.insert("clipped".to_string(), Value::Bool(true));
            self.changed = true;
        }
        Ok(self)
    }
}

/// `toolResultPrefix(text, chars)` (`server/tool-results.ts`): the first `chars` code units, without
/// half of a surrogate pair at the end.
pub fn tool_result_prefix(text: &str, chars: usize) -> String {
    let mut units: Vec<u16> = text.encode_utf16().take(chars).collect();
    if units
        .last()
        .is_some_and(|last| (0xd800..=0xdbff).contains(last))
    {
        units.pop();
    }
    String::from_utf16_lossy(&units)
}

impl Serialize for Message {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.changed {
            return self.fields.serialize(serializer);
        }
        let raw: &RawValue = serde_json::from_str(&self.raw).map_err(serde::ser::Error::custom)?;
        raw.serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(json: &str) -> Message {
        Message::from_stored(json.to_string()).expect("a message")
    }

    fn wire(message: Message) -> String {
        serde_json::to_string(&message.into_page().expect("a page message")).expect("JSON")
    }

    #[test]
    fn an_unchanged_message_is_answered_with_its_stored_text() {
        // 1e+21 and the escaped lone surrogate would both be rewritten by a parse and re-serialize.
        let json =
            r#"{"id":"m1","at":1e+21,"role":"bot","kind":"text","text":"a\ud83d","parentId":null}"#;
        assert!(
            Message::from_stored(json.to_string()).is_err(),
            "serde_json refuses a lone surrogate"
        );
        let json = r#"{"id":"m1","at":1e+21,"role":"bot","kind":"text","text":"a","parentId":null,"n":0.1}"#;
        assert_eq!(wire(stored(json)), json);
    }

    #[test]
    fn a_screen_frame_loses_its_image_and_keeps_its_field_order() {
        let json = r#"{"id":"s","at":1,"parentId":null,"role":"bot","kind":"screen","png":"AAAA","note":"x"}"#;
        assert_eq!(
            wire(stored(json)),
            r#"{"id":"s","at":1,"parentId":null,"role":"bot","kind":"screen","note":"x","hasImage":true}"#
        );
        let empty = r#"{"id":"s","at":1,"parentId":null,"role":"bot","kind":"screen","png":""}"#;
        assert_eq!(wire(stored(empty)), empty);
    }

    #[test]
    fn a_long_tool_output_is_clipped_in_place() {
        let long = "x".repeat(999) + "🚇tail";
        let json = serde_json::json!({
            "id": "t", "at": 1, "parentId": null, "role": "bot", "kind": "activity",
            "tool": { "name": "Bash", "output": long, "ok": true },
            "turnId": "u"
        })
        .to_string();
        let page: Value = serde_json::from_str(&wire(stored(&json))).unwrap();
        let tool = page["tool"].as_object().unwrap();
        // 999 units and the first half of the pair is dropped, so 999 remain.
        assert_eq!(tool["output"].as_str().unwrap(), "x".repeat(999));
        assert_eq!(tool["clipped"], Value::Bool(true));
        assert_eq!(
            tool.keys().collect::<Vec<_>>(),
            ["name", "output", "ok", "clipped"]
        );
        assert_eq!(
            page.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["id", "at", "parentId", "role", "kind", "tool", "turnId"]
        );
    }

    #[test]
    fn a_reply_carried_as_tool_output_stays_whole() {
        let long = "y".repeat(1_500);
        for key in ["relay", "roomRequest", "comm", "threadRef"] {
            let mut value = serde_json::json!({
                "id": "t", "at": 1, "parentId": null, "role": "bot", "kind": "activity",
                "tool": { "name": "ask", "output": long }
            });
            value[key] = serde_json::json!({ "to": "b" });
            let json = value.to_string();
            assert_eq!(wire(stored(&json)), json, "{key}");
        }
        let short = serde_json::json!({
            "id": "t", "at": 1, "parentId": null, "role": "bot", "kind": "activity",
            "tool": { "name": "ask", "output": "z".repeat(1_000) }
        })
        .to_string();
        assert_eq!(wire(stored(&short)), short);
    }

    #[test]
    fn a_legacy_row_chains_onto_the_row_before_it() {
        let mut first = stored(r#"{"id":"a","at":1,"role":"user","kind":"text","text":"hi"}"#);
        assert!(first.lacks_parent_id());
        first.chain_onto(None);
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            r#"{"id":"a","at":1,"role":"user","kind":"text","text":"hi","parentId":null}"#
        );
        let mut second = stored(r#"{"id":"b","at":2,"role":"bot","kind":"text","text":"yo"}"#);
        second.chain_onto(Some("a"));
        assert_eq!(second.parent_id(), Some("a"));
        let mut modern = stored(r#"{"id":"c","at":3,"parentId":null,"role":"bot","kind":"text"}"#);
        modern.chain_onto(Some("b"));
        assert_eq!(modern.parent_id(), None);
    }

    #[test]
    fn what_is_not_a_message_is_refused() {
        assert!(Message::from_stored("[]".to_string()).is_err());
        assert!(Message::from_stored("{\"id\":7}".to_string()).is_err());
        assert!(Message::from_stored("{".to_string()).is_err());
    }
}
