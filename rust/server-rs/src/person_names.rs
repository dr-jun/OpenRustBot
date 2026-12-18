//! What each person signed in to a self-hosted server chose to be called (`server/host/person-names.ts`, F10 / K202):
//! `<data>/person-names.json`, `{ v: 1, names: { <person key>: <name> } }`, written as
//! `JSON.stringify(file, null, 2) + "\n"` at mode 0600.
//!
//! A place where someone chose a name is the original's (`config.rs`): the names change what every turn calls a
//! person's lines, and that is not ported. A file that holds no chosen name reads as no file at all, so the place
//! stays here, and the one change this port makes to it is the original's answer to a person clearing their name:
//! the file written with no names.
//!
//! Not ported: choosing a name (`PUT /api/me` with a name that is kept): the route answers 501 before anything
//! is written.

use std::path::Path;

use serde_json::Value;

use crate::js::{Obj, stringify_pretty_raw, trim};

pub const PERSON_NAMES_FILE: &str = "person-names.json";
/// `DISPLAY_NAME_MAX`: characters, counted as code points.
pub const DISPLAY_NAME_MAX: usize = 60;

/// `\p{Cc}`: U+0000 to U+001F and U+007F to U+009F.
fn control(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

/// `cleanDisplayName`: the name as kept, or none when it is empty, longer than [`DISPLAY_NAME_MAX`] characters, or
/// holds a control character.
pub fn clean_display_name(raw: &str) -> Option<String> {
    let name = trim(raw);
    let length = name.chars().count();
    ((1..=DISPLAY_NAME_MAX).contains(&length) && !name.chars().any(control))
        .then(|| name.to_owned())
}

/// The names `createPersonNames` keeps from a file's text: `Object.entries(raw.names ?? {})`, each value a string
/// that [`clean_display_name`] keeps. Unreadable text, or `null`, keeps none.
pub fn chosen_names(text: &str) -> Vec<(String, String)> {
    let Some(Value::Object(raw)) = crate::js_text::json_parse(text) else {
        // `null.names` throws, and a number, a string or a list has no `names`: none chosen.
        return Vec::new();
    };
    let names = match raw.get("names") {
        None | Some(Value::Null) => return Vec::new(),
        Some(names) => names,
    };
    // `Object.entries` of a string lists its characters, of a list its items, of anything else not an object nothing.
    // (Whether any name is kept is what is asked, not their order.)
    let entries: Vec<(String, Value)> = match names {
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| (index.to_string(), item.clone()))
            .collect(),
        Value::String(text) => text
            .encode_utf16()
            .enumerate()
            .map(|(index, unit)| {
                let one = char::from_u32(u32::from(unit)).unwrap_or('\u{fffd}');
                (index.to_string(), Value::String(one.to_string()))
            })
            .collect(),
        _ => Vec::new(),
    };
    entries
        .into_iter()
        .filter_map(|(person, name)| Some((person, clean_display_name(name.as_str()?)?)))
        .collect()
}

/// Whether the place's `person-names.json` holds a name someone chose (a missing or unreadable file holds none).
pub fn has_chosen_names(data_dir: &Path) -> bool {
    std::fs::read(data_dir.join(PERSON_NAMES_FILE))
        .is_ok_and(|bytes| !chosen_names(&String::from_utf8_lossy(&bytes)).is_empty())
}

/// The file `save(session, null)` writes when no one has a chosen name.
pub fn cleared_text() -> String {
    let mut file = Obj::new();
    file.insert("v".into(), Value::from(1));
    file.insert("names".into(), Value::Object(Obj::new()));
    format!("{}\n", stringify_pretty_raw(&Value::Object(file)))
}

/// `save(session, null)` on a place where no one has a chosen name: the file, written with none.
pub fn save_cleared(data_dir: &Path) -> Result<(), String> {
    crate::store::write_atomic(&data_dir.join(PERSON_NAMES_FILE), &cleared_text())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_kept_trimmed_up_to_sixty_characters_without_control_characters() {
        assert_eq!(clean_display_name("  Sam  ").as_deref(), Some("Sam"));
        assert_eq!(
            clean_display_name(&"x".repeat(60)).as_deref(),
            Some("x".repeat(60).as_str())
        );
        assert_eq!(clean_display_name(&"x".repeat(61)), None);
        assert_eq!(
            clean_display_name(&"\u{1F600}".repeat(60)).as_deref(),
            Some("\u{1F600}".repeat(60).as_str())
        );
        assert_eq!(clean_display_name(&"\u{1F600}".repeat(61)), None);
        assert_eq!(clean_display_name("Al\u{7}ex"), None);
        assert_eq!(clean_display_name("Al\u{85}ex"), None);
        assert_eq!(clean_display_name("\u{a0}\u{3000}"), None);
        assert_eq!(
            clean_display_name("Al\u{200b}ex").as_deref(),
            Some("Al\u{200b}ex")
        );
    }

    #[test]
    fn a_file_holds_only_the_names_that_are_kept() {
        assert!(chosen_names("{}").is_empty());
        assert!(chosen_names("null").is_empty());
        assert!(chosen_names("not json").is_empty());
        assert!(chosen_names(r#"{"v":1,"names":{}}"#).is_empty());
        assert!(chosen_names(r#"{"v":1,"names":{"a":"","b":5,"c":"   ","d":null}}"#).is_empty());
        assert!(chosen_names(r#"{"names":7}"#).is_empty());
        assert_eq!(
            chosen_names(r#"{"v":1,"names":{"a":" Sam "}}"#),
            vec![("a".to_owned(), "Sam".to_owned())]
        );
        assert_eq!(chosen_names(r#"{"names":"ab"}"#).len(), 2);
        assert_eq!(
            chosen_names(r#"{"names":["Sam"]}"#),
            vec![("0".to_owned(), "Sam".to_owned())]
        );
        assert_eq!(cleared_text(), "{\n  \"v\": 1,\n  \"names\": {}\n}\n");
    }
}
