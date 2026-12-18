//! `server/usage-trace/detail.ts`: the one short line a usage trace shows beside a tool (the
//! query, the page, the file, the action), a page title a browser tool reported, and the first line
//! of an error. Typed text, messages and file bodies are never kept, and every line passes the
//! secret redaction ([`crate::redact::redact_secrets_in_text`]) before it is stored.
//!
//! JavaScript's rules kept: lengths and cuts in UTF-16 units (a pair cut in two keeps U+FFFD where
//! the original keeps half of it, ADR-037), its white space, `JSON.parse` of a string input (a
//! number too large for a double is `Infinity`), the WHATWG URL reading of a page (the `url`
//! crate), and a title's 120-unit capture.
//!
//! Who calls it (not wired here): the usage trace recorder (`server/usage-trace/recorder.ts`: a
//! tool's detail, error and page title as its events arrive), the tool server's timing receipts
//! (`server/drivers/agents-timing.ts`), and `GET /api/usage` rows (`server/routes/usage.ts`, which
//! clips a stored detail to [`DETAIL_MAX`] and an error to [`ERROR_MAX`]).

use serde_json::Value;

use crate::js::{slice_utf16, utf16_len};
use crate::js_text::{one_spaced, pattern};
use crate::memory_upkeep::json::{Js, parse};
use crate::redact::redact_secrets_in_text;
use crate::themes::schema::{js_from_value, js_string};
use crate::zod::own;

/// `DETAIL_MAX`.
pub const DETAIL_MAX: usize = 80;
/// `ERROR_MAX`.
pub const ERROR_MAX: usize = 120;

/// `clip`: one line of single spaces, redacted, cut to `max` units with an ellipsis; none when blank.
fn clip(text: &str, max: usize) -> Option<String> {
    let flat = redact_secrets_in_text(&one_spaced(text));
    if flat.is_empty() {
        return None;
    }
    Some(if utf16_len(&flat) > max {
        format!("{}…", slice_utf16(&flat, 0, max - 1))
    } else {
        flat
    })
}

pattern!(opens_object, r"^\s*\{", false);

/// `fieldsOf`: the call's arguments as an object, from an object or from JSON text of one.
fn fields_of(input: &Value) -> Option<Vec<(String, Js)>> {
    match input {
        Value::Object(_) => match js_from_value(input) {
            Js::Obj(entries) => Some(entries),
            _ => None,
        },
        Value::String(text) if opens_object().test(text) => match parse(text)? {
            Js::Obj(entries) => Some(entries),
            _ => None,
        },
        _ => None,
    }
}

/// `pageOf`: an http(s) address as host and path, without `www.` and without a bare `/`.
fn page_of(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    let mut host = url.host_str().unwrap_or_default().to_owned();
    if let Some(port) = url.port() {
        host.push_str(&format!(":{port}"));
    }
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let path = if url.path() == "/" { "" } else { url.path() };
    Some(format!("{host}{path}"))
}

const QUERY_KEYS: [&str; 6] = [
    "query",
    "q",
    "search",
    "search_query",
    "pattern",
    "searchTerm",
];
const PAGE_KEYS: [&str; 4] = ["url", "uri", "href", "link"];
const FILE_KEYS: [&str; 5] = ["file_path", "filePath", "path", "notebook_path", "file"];
const ACTION_KEYS: [&str; 4] = ["action", "operation", "method", "kind"];

pattern!(proxy_tool, r"^(?:use_tool|call_tool)$", false);

/// `text.replace(/[_-]+/g, " ")`.
fn spaced_words(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = false;
    for c in text.chars() {
        if c == '_' || c == '-' {
            if !run {
                out.push(' ');
            }
            run = true;
        } else {
            out.push(c);
            run = false;
        }
    }
    out
}

/// `toolDetail(name, input, summary)`: a tool's detail from its call: a shell summary, a parsed
/// preview, or nothing. Never the raw arguments. `input` is `None` where the original's is
/// `undefined`.
pub fn tool_detail(name: &str, input: Option<&Value>, summary: Option<&str>) -> Option<String> {
    if let Some(summary) = summary.filter(|summary| !summary.is_empty()) {
        return clip(summary, DETAIL_MAX);
    }
    let fields = fields_of(input?)?;
    let text = |key: &str| match own(&fields, key) {
        Some(Js::Str(text)) if !text.is_empty() => Some(text.as_str()),
        _ => None,
    };
    if let Some(query) = QUERY_KEYS.iter().find_map(|key| text(key)) {
        return clip(query, DETAIL_MAX);
    }
    if let Some(page) = PAGE_KEYS.iter().find_map(|key| text(key).and_then(page_of)) {
        return clip(&page, DETAIL_MAX);
    }
    if let Some(path) = FILE_KEYS.iter().find_map(|key| text(key)) {
        let parts: Vec<&str> = path
            .split(['\\', '/'])
            .filter(|part| !part.is_empty())
            .collect();
        let last_two = parts[parts.len().saturating_sub(2)..].join("/");
        return clip(&last_two, DETAIL_MAX);
    }
    if let Some(command) = text("command") {
        return clip(command, DETAIL_MAX);
    }
    let bare = crate::tool_surface::without_namespace(name);
    if let Some(action) = ACTION_KEYS.iter().find_map(|key| text(key)) {
        return clip(&spaced_words(action), DETAIL_MAX);
    }
    if let Some(Js::Str(called)) = own(&fields, "name")
        && proxy_tool().test(&bare)
    {
        return clip(called, DETAIL_MAX);
    }
    if let Some(Js::Arr(coordinate)) = own(&fields, "coordinate")
        && coordinate.len() == 2
    {
        let joined = coordinate
            .iter()
            .map(|item| match item {
                Js::Null | Js::Undefined => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(", ");
        return clip(&format!("at {joined}"), DETAIL_MAX);
    }
    None
}

pattern!(
    title,
    r#"(?:^|\n|"|\b)(?:page )?title["']?\s*[:=]\s*["']?([^"'\n]{1,120})"#,
    true
);

/// `pageTitle(output)`: a page title a browser tool reported, when its output states one.
pub fn page_title(output: Option<&Value>) -> Option<String> {
    let output = output?.as_str()?;
    let found = title().find(output)?;
    // The original's capture counts UTF-16 units; this engine's counts characters.
    let captured = slice_utf16(found.get(1)?, 0, 120);
    clip(&captured, 60)
}

/// `errorLine(output)`: the first line of an error that is not blank.
pub fn error_line(output: Option<&Value>) -> Option<String> {
    let output = output?.as_str()?;
    let first = output
        .split('\n')
        .find(|line| !crate::js::trim(line).is_empty())?;
    clip(first, ERROR_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_detail_is_one_short_line() {
        assert_eq!(
            tool_detail(
                "WebFetch",
                Some(&json!({ "url": "https://www.example.com/a/b?q=1" })),
                None
            )
            .as_deref(),
            Some("example.com/a/b")
        );
        assert_eq!(
            tool_detail(
                "Read",
                Some(&json!({ "file_path": "/Users/me/project/src/main.rs" })),
                None
            )
            .as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(
            tool_detail("x", Some(&json!({ "query": "   " })), None),
            None
        );
        assert_eq!(
            page_title(Some(&json!("Page Title: Hello there\nmore"))).as_deref(),
            Some("Hello there")
        );
        assert_eq!(
            error_line(Some(&json!("\n  \nboom\nmore"))).as_deref(),
            Some("boom")
        );
    }
}
