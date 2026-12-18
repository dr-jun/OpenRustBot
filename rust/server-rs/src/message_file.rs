//! Hardened message file resolver, Markdown link/attachment/image extractor, folder lister,
//! delivered-copy fallback, and short-lived media links (`server/message-file.ts`,
//! `server/message-media-links.ts`, `server/bot-attachment.ts`, `server/secret-folder.ts`,
//! `shared/markdown-plain-paths.ts`, `shared/markdown-windows-paths.ts`, F29 / K211).
//!
//! Whether a message links to a file is read off the same tree the original reads it off: the message is
//! parsed as CommonMark by markdown-rs, micromark's sibling ([`Parsed`] says where the two part and what is
//! done about it), and the original's two extensions are applied to that tree. `scripts/record-message-links.mjs`
//! records what the original answers for some 6,000 texts and 2,700 other inputs
//! (`tests/data/message-links-cases.json`); `message_file/tests.rs` replays every one.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use fancy_regex::Regex as FancyRegex;
use markdown::mdast::Node as MarkdownNode;
use regex::Regex;
use serde_json::{Map, Value, json};
use unicode_normalization::UnicodeNormalization;
use url::Url;

use crate::attachments::{AudioRange, PREVIEW_MAX_BYTES};
use crate::js::Obj;

pub const SECRET_FOLDER: &str = ".openmausbot-secrets";
pub const SECRET_FILE_REFUSAL: &str = "That file holds a secret the person gave for your own commands only: it cannot be opened from chat, attached, published, uploaded or read by a helper.";

pub const MESSAGE_FILE_MAX_BYTES: u64 = PREVIEW_MAX_BYTES as u64;
pub const MESSAGE_FILE_DOWNLOAD_MAX_BYTES: u64 = 500 * 1024 * 1024;
pub const MESSAGE_FOLDER_MAX_ENTRIES: usize = 200;

pub const MESSAGE_MEDIA_IDLE_MS: u64 = 15 * 60_000;
pub const MESSAGE_MEDIA_MAX_AGE_MS: u64 = 4 * 60 * 60_000;
pub const MESSAGE_MEDIA_MAX_LINKS: usize = 512;
pub const MESSAGE_MEDIA_RANGE_MAX_BYTES: u64 = 8 * 1024 * 1024;

pub const STREAMABLE_MEDIA_MIMES: &[&str] = &[
    "video/mp4",
    "video/webm",
    "video/quicktime",
    "video/x-m4v",
    "audio/mpeg",
    "audio/mp4",
    "audio/aac",
    "audio/wav",
    "audio/ogg",
    "audio/opus",
    "audio/flac",
];

static SCHEME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z][a-z0-9+.-]*:").expect("static regex compiles"));

static DRIVE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z]:[\\/]").expect("static regex compiles"));

static FILE_DRIVE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^/[a-z]:[\\/]").expect("static regex compiles"));

static ATTACHED_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^<attached-(?:image|file)[\t ]+path="([^"\r\n]*)"(?:[\t ]+name="([^"\r\n]*)")?[\t ]*/>$"#)
        .expect("static regex compiles")
});

#[derive(Debug, Clone, PartialEq)]
pub struct MessageFileError {
    pub status: u16,
    pub message: String,
    pub code: Option<&'static str>,
    pub error_key: Option<&'static str>,
    pub error_params: Option<Box<Map<String, Value>>>,
}

impl MessageFileError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
            error_key: None,
            error_params: None,
        }
    }

    pub fn with_code(status: u16, message: impl Into<String>, code: &'static str) -> Self {
        Self {
            status,
            message: message.into(),
            code: Some(code),
            error_key: None,
            error_params: None,
        }
    }

    /// Formats the error body identically to `server/index.ts:15056-15060`:
    /// only `"outside_workspace"` and `"file_too_large"` are exposed in `"code"`.
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("error".to_owned(), Value::String(self.message.clone()));
        if let Some(code) = self.code
            && matches!(code, "outside_workspace" | "file_too_large")
        {
            obj.insert("code".to_owned(), Value::String(code.to_owned()));
        }
        if let Some(key) = self.error_key {
            obj.insert("errorKey".to_owned(), Value::String(key.to_owned()));
        }
        if let Some(params) = &self.error_params {
            obj.insert("errorParams".to_owned(), Value::Object((**params).clone()));
        }
        Value::Object(obj)
    }
}

pub struct OpenedMessageFile {
    pub file: File,
    pub bytes: u64,
    pub name: String,
    pub mime: &'static str,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageFolderEntry {
    pub name: String,
    pub bytes: u64,
    pub mime: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageFolderListing {
    pub name: String,
    pub entries: Vec<MessageFolderEntry>,
    pub truncated: bool,
}

/// `inSecretFolder(path)` (`server/secret-folder.ts:9-11`).
pub fn in_secret_folder(path: &str) -> bool {
    path.split(['/', '\\']).any(|part| part == SECRET_FOLDER)
}

/// `messageFileRoots(options)` (`server/message-file.ts:29-41`).
pub fn message_file_roots(
    sender_workspace: &Path,
    attachments: &Path,
    pinned_cwd: Option<Option<&str>>,
    configured_cwd: Option<&str>,
) -> Vec<PathBuf> {
    let conversation_root = match pinned_cwd {
        None => configured_cwd,
        Some(pinned) => pinned,
    };
    let mut out = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    if let Some(root) = conversation_root {
        push_unique(PathBuf::from(root));
    }
    push_unique(sender_workspace.to_path_buf());
    push_unique(attachments.to_path_buf());
    out
}

fn megabytes(bytes: u64, ceil: bool) -> String {
    let scaled = (bytes as f64) / (1024.0 * 102.4);
    let rounded = if ceil { scaled.ceil() } else { scaled.round() } / 10.0;
    format!("{} MB", auth_rs::js::number_text(rounded))
}

fn file_too_large(bytes: u64, limit: u64, path: &Path) -> MessageFileError {
    let size = megabytes(bytes, true);
    let limit_text = megabytes(limit, false);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("download")
        .to_owned();
    let message = format!(
        "This file is {size}, over the {limit_text} limit for opening files from chat. The file itself is still saved as {name}."
    );
    let mut params = Map::new();
    params.insert("size".to_owned(), Value::String(size));
    params.insert("limit".to_owned(), Value::String(limit_text));
    params.insert("name".to_owned(), Value::String(name));
    MessageFileError {
        status: 413,
        message,
        code: Some("file_too_large"),
        error_key: Some("serverError.file.tooLarge"),
        error_params: Some(Box::new(params)),
    }
}

fn outside_workspace() -> MessageFileError {
    MessageFileError::with_code(
        403,
        "the linked file is outside this conversation's workspace",
        "outside_workspace",
    )
}

fn percent_decode_utf8(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(());
            }
            let hi = (bytes[i + 1] as char).to_digit(16).ok_or(())?;
            let lo = (bytes[i + 2] as char).to_digit(16).ok_or(())?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

fn decode_path_with_suffix_removed(href: &str) -> Result<String, MessageFileError> {
    let cut = href.find(['?', '#']).unwrap_or(href.len());
    let path = &href[..cut];
    if path.is_empty() {
        return Err(MessageFileError::new(
            400,
            "path must be a non-empty file link",
        ));
    }
    percent_decode_utf8(path)
        .map_err(|_| MessageFileError::new(400, "path must be a valid file link"))
}

/// A `file:` URL as `new URL(href)` reads it: the WHATWG parser's file states, written out because the
/// `url` crate drops the empty segments of `file:////host/share` and keeps `C|` where the standard writes
/// `C:`. The path is kept as spelled apart from that: what the standard would percent-encode,
/// `decodeURIComponent` decodes straight back.
struct FileUrl {
    /// `url.hostname`, empty for none and for `localhost`.
    host: String,
    /// `url.pathname`, not percent-encoded any further.
    pathname: String,
    /// `url.search` is not empty.
    has_query: bool,
    /// `url.hash` is not empty.
    has_fragment: bool,
}

impl FileUrl {
    /// `None`: not a `file:` URL. `Some(Err(()))`: one that `new URL` refuses (its host does not parse).
    fn parse(href: &str) -> Option<Result<Self, ()>> {
        // Leading and trailing C0 controls and spaces go, and tabs and line endings anywhere.
        let cleaned: String = href
            .trim_matches(|ch: char| ch <= ' ')
            .chars()
            .filter(|ch| !matches!(ch, '\t' | '\n' | '\r'))
            .collect();
        let (scheme, rest) = cleaned.split_once(':')?;
        if !scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let slash = |text: &str| text.starts_with(['/', '\\']);
        let drive_letter = |text: &str| {
            let bytes = text.as_bytes();
            bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && matches!(bytes[1], b':' | b'|')
        };

        let mut host = String::new();
        let path_input = if slash(rest) && slash(&rest[1..]) {
            // `file://`: what stands up to the next slash is the host, unless it is a drive letter.
            let after = &rest[2..];
            let end = after.find(['/', '\\']).unwrap_or(after.len());
            let buffer = &after[..end];
            if drive_letter(buffer) {
                after
            } else {
                if !buffer.is_empty() {
                    host = match url::Host::parse(buffer) {
                        Ok(parsed) => parsed.to_string(),
                        Err(_) => return Some(Err(())),
                    };
                    if host == "localhost" {
                        host.clear();
                    }
                }
                let remainder = &after[end..];
                if slash(remainder) {
                    &remainder[1..]
                } else {
                    remainder
                }
            }
        } else if slash(rest) {
            &rest[1..]
        } else {
            rest
        };

        let mut path: Vec<String> = Vec::new();
        let segments: Vec<&str> = path_input.split(['/', '\\']).collect();
        for (index, segment) in segments.iter().enumerate() {
            let last = index + 1 == segments.len();
            let lower = segment.to_ascii_lowercase();
            if matches!(lower.as_str(), ".." | ".%2e" | "%2e." | "%2e%2e") {
                // A drive letter is never left behind.
                let at_drive = path.len() == 1 && drive_letter(&path[0]) && path[0].ends_with(':');
                if !at_drive {
                    path.pop();
                }
                if last {
                    path.push(String::new());
                }
            } else if matches!(lower.as_str(), "." | "%2e") {
                if last {
                    path.push(String::new());
                }
            } else if path.is_empty() && drive_letter(segment) {
                path.push(format!("{}:", &segment[..1]));
            } else {
                path.push((*segment).to_owned());
            }
        }
        Some(Ok(Self {
            host,
            pathname: format!("/{}", path.join("/")),
            has_query: !query.is_empty(),
            has_fragment: !fragment.is_empty(),
        }))
    }
}

pub fn referenced_path(
    href: &str,
    portable_file_url: bool,
    allow_forward_slash_unc: bool,
) -> Result<String, MessageFileError> {
    if href.is_empty() || href.len() > 8_192 || href.contains('\0') {
        return Err(MessageFileError::new(
            400,
            "path must be a non-empty file link",
        ));
    }
    if DRIVE_RE.is_match(href) || href.starts_with("\\\\") {
        return decode_path_with_suffix_removed(href);
    }
    if href.starts_with("//") {
        if !allow_forward_slash_unc {
            return Err(MessageFileError::new(
                400,
                "protocol-relative web links are not local files",
            ));
        }
        return decode_path_with_suffix_removed(href);
    }
    if SCHEME_RE.is_match(href) {
        let invalid = || MessageFileError::new(400, "path must be a valid file link");
        let Some(url) = FileUrl::parse(href) else {
            // Another scheme: `new URL` either refuses it or it is not a file link.
            return Err(match Url::parse(href) {
                Ok(_) => MessageFileError::new(400, "only local file links can be downloaded here"),
                Err(_) => invalid(),
            });
        };
        let url = url.map_err(|()| invalid())?;
        if url.has_query || url.has_fragment {
            return Err(MessageFileError::new(
                400,
                "only local file links can be downloaded here",
            ));
        }
        if !url.host.is_empty() {
            let decoded = percent_decode_utf8(&url.pathname).map_err(|()| invalid())?;
            return Ok(format!("//{}{decoded}", url.host));
        }
        if !portable_file_url {
            // Node's `fileURLToPath` refuses an encoded slash before it decodes.
            let lower = url.pathname.to_ascii_lowercase();
            if lower.contains("%2f") {
                return Err(invalid());
            }
            return percent_decode_utf8(&url.pathname).map_err(|()| invalid());
        }
        let decoded = percent_decode_utf8(&url.pathname).map_err(|()| invalid())?;
        // WHATWG file URLs spell drive paths /C:/... on every host; strip only that sentinel.
        if FILE_DRIVE_RE.is_match(&decoded) {
            return Ok(decoded[1..].to_owned());
        }
        return Ok(decoded);
    }
    decode_path_with_suffix_removed(href)
}

pub fn referenced_file_name(href: &str) -> Option<String> {
    let path = referenced_path(href, true, true).ok()?;
    let last = path.rsplit(['/', '\\']).next()?;
    if last.is_empty() {
        None
    } else {
        Some(last.to_owned())
    }
}

/// Node's `normalizeString`: the segments of `path` with `.` dropped and `..` resolved.
/// `allow_above_root`: a `..` with nothing left to leave is kept.
fn normalize_segments(path: &str, allow_above_root: bool, windows: bool) -> String {
    let separator = if windows { "\\" } else { "/" };
    let is_separator = |ch: char| ch == '/' || (windows && ch == '\\');
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split(is_separator) {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if allow_above_root {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    parts.join(separator)
}

/// `posix.normalize(path)`.
fn posix_normalize_lexical(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut out = normalize_segments(path, !absolute, false);
    if out.is_empty() {
        return if absolute {
            "/".to_owned()
        } else if trailing {
            "./".to_owned()
        } else {
            ".".to_owned()
        };
    }
    if trailing {
        out.push('/');
    }
    if absolute { format!("/{out}") } else { out }
}

/// `posix.resolve(path)` of an absolute path.
fn posix_resolve_abs(path: &str) -> String {
    format!("/{}", normalize_segments(path, false, false))
}

/// `win32.resolve(path)` of a path that starts with a drive and a separator, or with two separators:
/// the only kinds `referencedPathIdentity` hands it, and for those the working directory never counts.
fn win32_resolve_lexical(path: &str) -> String {
    let bytes = path.as_bytes();
    let is_separator = |index: usize| matches!(bytes.get(index), Some(b'/' | b'\\'));
    let run = |mut index: usize, separators: bool| {
        while index < bytes.len() && is_separator(index) == separators {
            index += 1;
        }
        index
    };
    let mut device = String::new();
    let mut root_end = 0;
    if bytes.len() == 1 {
        root_end = usize::from(is_separator(0));
    } else if is_separator(0) {
        if is_separator(1) {
            // A UNC root is `\\server\share`; anything less is a path from the root of no drive.
            let server_end = run(2, false);
            if server_end < bytes.len() && server_end != 2 {
                let share_start = run(server_end, true);
                if share_start < bytes.len() && share_start != server_end {
                    let share_end = run(share_start, false);
                    let server = &path[2..server_end];
                    if server != "." && server != "?" {
                        device = format!("\\\\{server}\\{}", &path[share_start..share_end]);
                        root_end = share_end;
                    } else {
                        device = format!("\\\\{server}");
                        root_end = 4;
                    }
                }
            }
        } else {
            root_end = 1;
        }
    } else if bytes[0].is_ascii_alphabetic() && bytes.get(1) == Some(&b':') {
        device = path[..2].to_owned();
        root_end = if is_separator(2) { 3 } else { 2 };
    }
    let tail = path.get(root_end..).unwrap_or("");
    format!("{device}\\{}", normalize_segments(tail, false, true))
}

/// `referencedPathIdentity(href, allowForwardSlashUNC)` (`server/message-file.ts:139-146`).
pub fn referenced_path_identity(
    href: &str,
    allow_forward_slash_unc: bool,
) -> Result<String, MessageFileError> {
    let path = referenced_path(href, true, allow_forward_slash_unc)?;
    if DRIVE_RE.is_match(&path) || path.starts_with("\\\\") || path.starts_with("//") {
        return Ok(format!("windows:{}", win32_resolve_lexical(&path)));
    }
    if path.starts_with('/') {
        return Ok(format!("posix:{}", posix_resolve_abs(&path)));
    }
    Ok(format!("relative:{}", posix_normalize_lexical(&path)))
}

/// Single-pass HTML entity decode (`server/message-file.ts:242-256`).
pub fn decode_attachment_attribute(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(tail) = after.strip_prefix("&quot;") {
            out.push('"');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&lt;") {
            out.push('<');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&gt;") {
            out.push('>');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&amp;") {
            out.push('&');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&#9;") {
            out.push('\t');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&#10;") {
            out.push('\n');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&#13;") {
            out.push('\r');
            rest = tail;
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

fn utf8_prefix(value: &str, max_bytes: usize) -> &str {
    let mut end = 0;
    for (idx, ch) in value.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &value[..end]
}

/// `posix.extname(path)`, Node's own walk from the end: no extension for a name that is all dots up to
/// its last one (`.bashrc`, `..`), and `.` for a name that ends in a dot.
fn path_extname(path: &str) -> &str {
    let bytes = path.as_bytes();
    let mut start_dot: Option<usize> = None;
    let mut start_part = 0;
    let mut end: Option<usize> = None;
    let mut matched_slash = true;
    // 0: nothing seen before the dot, 1: only dots, -1: another character.
    let mut pre_dot_state = 0i8;
    for i in (0..bytes.len()).rev() {
        if bytes[i] == b'/' {
            if !matched_slash {
                start_part = i + 1;
                break;
            }
            continue;
        }
        if end.is_none() {
            matched_slash = false;
            end = Some(i + 1);
        }
        if bytes[i] == b'.' {
            if start_dot.is_none() {
                start_dot = Some(i);
            } else if pre_dot_state != 1 {
                pre_dot_state = 1;
            }
        } else if start_dot.is_some() {
            pre_dot_state = -1;
        }
    }
    let (Some(start_dot), Some(end)) = (start_dot, end) else {
        return "";
    };
    if pre_dot_state == 0
        || (pre_dot_state == 1 && start_dot == end - 1 && start_dot == start_part + 1)
    {
        return "";
    }
    &path[start_dot..end]
}

fn bounded_display_name(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let ext = path_extname(value);
    if !ext.is_empty() && ext.len() <= 32 && ext.len() < max_bytes {
        let stem = utf8_prefix(&value[..value.len() - ext.len()], max_bytes - ext.len());
        if !stem.is_empty() {
            return format!("{stem}{ext}");
        }
    }
    let clipped = utf8_prefix(value, max_bytes);
    if clipped.is_empty() {
        "download".to_owned()
    } else {
        clipped.to_owned()
    }
}

pub fn safe_display_name(value: &str) -> String {
    let portable = value.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = portable
        .chars()
        .map(|ch| {
            let code = ch as u32;
            let invalid = code <= 31
                || (127..=159).contains(&code)
                || (0x202a..=0x202e).contains(&code)
                || (0x2066..=0x2069).contains(&code);
            if invalid { '_' } else { ch }
        })
        .collect();
    let trimmed = auth_rs::js::trim(&clean);
    let candidate = if trimmed.is_empty() {
        "download"
    } else {
        trimmed
    };
    bounded_display_name(candidate, 180)
}

/// `/^[A-Za-z]:(?:[\\/]|$)/` of `shared/markdown-windows-paths.ts`.
fn starts_as_drive(decoded: &str) -> bool {
    let bytes = decoded.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || matches!(bytes[2], b'\\' | b'/'))
}

/// What CommonMark makes of a destination or title as it is spelled: `\` before ASCII punctuation is an
/// escape and `&name;`, `&#1;`, `&#x1;` are character references.
///
/// `windows_paths` is the original's `windowsPathDestinations` (`shared/markdown-windows-paths.ts`): once what
/// has been decoded so far starts with a drive letter, a backslash before punctuation stays a path separator,
/// except before `\`, `(`, `)`, `<` and `>`.
fn decode_spelled(raw: &str, windows_paths: bool) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            let escaped = bytes[i + 1];
            if windows_paths
                && starts_as_drive(&out)
                && !matches!(escaped, b'\\' | b'(' | b')' | b'<' | b'>')
            {
                out.push('\\');
            }
            out.push(escaped as char);
            i += 2;
            continue;
        }
        if bytes[i] == b'&'
            && let Some((decoded, length)) = character_reference(&raw[i..])
        {
            out.push_str(&decoded);
            i += length;
            continue;
        }
        let ch = raw[i..].chars().next().unwrap_or('\u{fffd}');
        // micromark hands U+0000 on as U+FFFD.
        out.push(if ch == '\0' { '\u{fffd}' } else { ch });
        i += ch.len_utf8();
    }
    out
}

/// A character reference at the start of `rest` (which starts with `&`): what it stands for and its length.
fn character_reference(rest: &str) -> Option<(String, usize)> {
    let bytes = rest.as_bytes();
    let end = rest.find(';')?;
    let body = &rest[1..end];
    if let Some(number) = body.strip_prefix('#') {
        if let Some(hex) = number.strip_prefix(['x', 'X']) {
            let valid = (1..=6).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit());
            return valid.then(|| (markdown::decode_numeric(hex, 16), end + 1));
        }
        let valid = (1..=7).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit());
        return valid.then(|| (markdown::decode_numeric(number, 10), end + 1));
    }
    if body.is_empty() || body.len() > 31 || !bytes[1..end].iter().all(u8::is_ascii_alphanumeric) {
        return None;
    }
    markdown::decode_named(body, true).map(|decoded| (decoded, end + 1))
}

/// A link destination starting at `at`: how it is spelled (without `<` and `>`) and where it ends.
/// The two forms of micromark's destination factory.
fn spelled_destination(source: &str, at: usize, balance_limit: usize) -> Option<(&str, usize)> {
    let bytes = source.as_bytes();
    if at >= bytes.len() {
        return None;
    }
    if bytes[at] == b'<' {
        let mut i = at + 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if i + 1 < bytes.len() && matches!(bytes[i + 1], b'<' | b'>' | b'\\') => {
                    i += 2
                }
                b'>' => return Some((&source[at + 1..i], i + 1)),
                b'<' | b'\n' | b'\r' => return None,
                _ => i += 1,
            }
        }
        return None;
    }
    let mut balance = 0usize;
    let mut i = at;
    loop {
        let byte = bytes.get(i).copied();
        let ends = matches!(byte, None | Some(b')' | b' ' | b'\t' | b'\n' | b'\r'));
        if balance == 0 && ends {
            break;
        }
        match byte {
            Some(b'(') if balance < balance_limit => {
                balance += 1;
                i += 1;
            }
            Some(b')') => {
                balance -= 1;
                i += 1;
            }
            None | Some(b' ' | b'(') => return None,
            Some(control) if control < 0x20 || control == 0x7f => return None,
            Some(b'\\') if matches!(bytes.get(i + 1), Some(b'(' | b')' | b'\\')) => i += 2,
            Some(_) => i += 1,
        }
    }
    (i > at).then(|| (&source[at..i], i))
}

/// Spaces and tabs, at most one line ending, and spaces and tabs again. `quoted`: the line after the ending
/// may start with block quote markers, which belong to the quote and not to the link.
fn skip_link_whitespace(source: &str, mut at: usize, quoted: bool) -> usize {
    let bytes = source.as_bytes();
    let blanks = |mut i: usize| {
        while matches!(bytes.get(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        i
    };
    at = blanks(at);
    let after_ending = match (bytes.get(at), bytes.get(at + 1)) {
        (Some(b'\r'), Some(b'\n')) => at + 2,
        (Some(b'\r' | b'\n'), _) => at + 1,
        _ => return at,
    };
    at = blanks(after_ending);
    while quoted && bytes.get(at) == Some(&b'>') {
        at = blanks(at + 1);
    }
    at
}

/// What two titles have in common however their lines were indented or quoted.
fn title_letters(title: &str) -> String {
    title
        .chars()
        .filter(|ch| !matches!(ch, ' ' | '\t' | '\r' | '\n' | '>'))
        .collect()
}

/// The resource `(destination "title")` that starts at `open` and must end where `source` ends: how its
/// destination is spelled, if it decodes to the `url` and `title` the parser found.
fn spelled_resource_destination<'a>(
    source: &'a str,
    open: usize,
    url: &str,
    title: Option<&str>,
    quoted: bool,
) -> Option<&'a str> {
    let bytes = source.as_bytes();
    let at = skip_link_whitespace(source, open + 1, quoted);
    let (spelled, after) = spelled_destination(source, at, 32)?;
    if decode_spelled(spelled, false) != url {
        return None;
    }
    let mut next = skip_link_whitespace(source, after, quoted);
    let mut found_title = None;
    if next > after && matches!(bytes.get(next), Some(b'"' | b'\'' | b'(')) {
        let close = if bytes[next] == b'(' {
            b')'
        } else {
            bytes[next]
        };
        let mut i = next + 1;
        loop {
            match bytes.get(i).copied() {
                None => return None,
                Some(b'\\') if bytes.get(i + 1).is_some_and(|b| *b == close || *b == b'\\') => {
                    i += 2
                }
                Some(byte) if byte == close => break,
                Some(_) => i += 1,
            }
        }
        found_title = Some(&source[next + 1..i]);
        next = skip_link_whitespace(source, i + 1, quoted);
    }
    if bytes.get(next) != Some(&b')') || next + 1 != source.len() {
        return None;
    }
    let same_title = match (found_title, title) {
        (None, None) => true,
        (Some(found), Some(wanted)) => {
            title_letters(&decode_spelled(found, false)) == title_letters(&without_nul(wanted))
        }
        _ => false,
    };
    same_title.then_some(spelled)
}

/// The `url` of a link or image as the original's parser gives it. markdown-rs decodes the destination the
/// CommonMark way; the original adds `windowsPathDestinations`, which needs the destination as spelled, and
/// markdown-rs does not hand that out. So the destination is found again in the node's own source: at the
/// `](` whose resource runs to the end of the node and decodes to the very url and title markdown-rs found.
/// Without such a place the CommonMark url stands, which can only lose a backslash and so refuse a path.
fn resource_url(source: &str, label_end: Option<usize>, url: &str, title: Option<&str>) -> String {
    // The Windows reading differs only for a drive path spelled with a backslash.
    let bytes = url.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if !drive || !source.contains('\\') {
        return url.to_owned();
    }
    let candidates: Vec<usize> = match label_end {
        Some(at) => source[at..]
            .find("](")
            .map(|i| at + i)
            .into_iter()
            .collect(),
        None => source.match_indices("](").map(|(i, _)| i).collect(),
    };
    for quoted in [true, false] {
        for at in &candidates {
            if let Some(spelled) = spelled_resource_destination(source, at + 1, url, title, quoted)
            {
                return decode_spelled(spelled, true);
            }
        }
    }
    url.to_owned()
}

/// The `url` of a definition as the original's parser gives it: see [`resource_url`].
fn definition_url(source: &str, url: &str) -> String {
    let bytes = url.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if !drive || !source.contains('\\') {
        return url.to_owned();
    }
    // `[label]:` — a label holds no unescaped bracket.
    let source_bytes = source.as_bytes();
    let mut i = 1;
    while i < source_bytes.len() && source_bytes[i] != b']' {
        i += if source_bytes[i] == b'\\' { 2 } else { 1 };
    }
    if source_bytes.get(i + 1) != Some(&b':') {
        return url.to_owned();
    }
    // The destination is the first thing after the colon that is neither blank nor a quote marker.
    for at in i + 2..source.len() {
        if !source.is_char_boundary(at)
            || matches!(source_bytes[at], b' ' | b'\t' | b'\r' | b'\n')
            || !matches!(
                source_bytes[at - 1],
                b' ' | b'\t' | b'\r' | b'\n' | b':' | b'>'
            )
        {
            continue;
        }
        if let Some((spelled, after)) = spelled_destination(source, at, usize::MAX)
            && matches!(
                source_bytes.get(after),
                None | Some(b' ' | b'\t' | b'\r' | b'\n')
            )
            && decode_spelled(spelled, false) == url
        {
            return decode_spelled(spelled, true);
        }
    }
    url.to_owned()
}

/// micromark reads U+0000 as U+FFFD, so every value the original sees holds the latter; markdown-rs
/// hands the former on.
fn without_nul(value: &str) -> std::borrow::Cow<'_, str> {
    if value.contains('\0') {
        std::borrow::Cow::Owned(value.replace('\0', "\u{fffd}"))
    } else {
        std::borrow::Cow::Borrowed(value)
    }
}

/// One change to the text markdown-rs is given, so that it reads a place the way micromark does.
struct Repair {
    at: usize,
    remove: usize,
    insert: String,
}

/// The most repairs one text gets. A text that needs more is read as holding no link at all.
const REPAIRS_MAX: usize = 256;

/// HTML tag names that open an HTML block able to interrupt a paragraph (CommonMark's kinds 1 and 6).
const HTML_INTERRUPTING_NAMES: &[&str] = &[
    "address",
    "article",
    "aside",
    "base",
    "basefont",
    "blockquote",
    "body",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hr",
    "html",
    "iframe",
    "legend",
    "li",
    "link",
    "main",
    "menu",
    "menuitem",
    "nav",
    "noframes",
    "ol",
    "optgroup",
    "option",
    "p",
    "param",
    "search",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "track",
    "ul",
];

/// The text markdown-rs parsed and the tree it made of it.
///
/// markdown-rs 1.0.0 is micromark's sibling and reads inline Markdown as micromark does, but it loses track
/// of whether a line interrupts a paragraph in a few places, and micromark has one such place of its own.
/// Each is a shape of the tree that CommonMark cannot produce, so it is found in the tree and the text is
/// changed, there and only there, into one that markdown-rs reads the way micromark reads the original:
///
/// 1. micromark only: straight after an indented code block, a list must be able to interrupt a paragraph
///    (a bullet or `1.` followed by text). Any other item is plain text: its marker gets a backslash.
/// 2. markdown-rs only: on the line after a paragraph line, an indented line or a lone HTML tag starts
///    indented code or an HTML block where the paragraph should go on. The indentation is removed, the
///    tag is joined to the line before.
/// 3. markdown-rs only: on the line after a paragraph line, a list that cannot interrupt a paragraph
///    starts all the same. Its marker gets a backslash.
/// 4. markdown-rs only: a block quote or list that starts on the line after a paragraph line reads its
///    own first line as if that still interrupted the paragraph, so indented code or a lone HTML tag
///    there stays a paragraph. A blank line is put before it.
/// 5. markdown-rs only: a lone HTML tag on the line after a paragraph inside a block quote or list item
///    starts an HTML block outside that container, which then runs on. micromark starts it inside (it
///    lets such a tag start on a lazy line). The tag is written into the container.
/// 6. markdown-rs only: `---` on the line after a definition or a heading is read as the start of a
///    paragraph. It is a thematic break and is written as `***`.
///
/// A definition counts as a paragraph line throughout: it is read off the start of one.
struct Parsed<'a> {
    tree: MarkdownNode,
    source: std::borrow::Cow<'a, str>,
    /// For each byte of `source`, and for its end, the byte of the unrepaired text it stands for.
    origin: Option<Vec<usize>>,
}

impl<'a> Parsed<'a> {
    fn of(body: &'a str) -> Option<Self> {
        let mut source = std::borrow::Cow::Borrowed(body);
        let mut origin: Option<Vec<usize>> = None;
        for _ in 0..=REPAIRS_MAX {
            let tree = parse_markdown(&source)?;
            let Some(repair) = find_repair(&tree, &source) else {
                return Some(Self {
                    tree,
                    source,
                    origin,
                });
            };
            let map = origin.get_or_insert_with(|| (0..=source.len()).collect());
            let stands_for = map[repair.at];
            map.splice(
                repair.at..repair.at + repair.remove,
                std::iter::repeat_n(stands_for, repair.insert.len()),
            );
            source
                .to_mut()
                .replace_range(repair.at..repair.at + repair.remove, &repair.insert);
        }
        None
    }

    /// The byte of the unrepaired text that byte `at` of the parsed text stands for.
    fn original(&self, at: usize) -> usize {
        self.origin.as_ref().map_or(at, |map| map[at])
    }
}

/// `fromMarkdown(body)`'s tree as [`Parsed`] reads it, and for each byte of the text it was read
/// off (and for its end) the byte of `body` it stands for. None where markdown-rs cannot read it.
pub(crate) fn commonmark_tree(body: &str) -> Option<(MarkdownNode, Vec<usize>)> {
    let parsed = Parsed::of(body)?;
    let origin = parsed
        .origin
        .unwrap_or_else(|| (0..=parsed.source.len()).collect());
    Some((parsed.tree, origin))
}

/// Plain CommonMark, as `fromMarkdown` with no syntax extension. It refuses nothing but MDX, which is off.
/// markdown-rs 1.0.0 panics on a few texts ("Cannot push to non-parent"); such a text is read as holding no
/// link at all rather than taking the request down.
fn parse_markdown(source: &str) -> Option<MarkdownNode> {
    std::panic::catch_unwind(|| markdown::to_mdast(source, &markdown::ParseOptions::default()))
        .ok()?
        .ok()
}

fn find_repair(node: &MarkdownNode, source: &str) -> Option<Repair> {
    let children = node.children()?;
    for (index, child) in children.iter().enumerate() {
        if index > 0
            && let Some(repair) = repair_between(&children[index - 1], child, source)
        {
            return Some(repair);
        }
        if let Some(repair) = find_repair(child, source) {
            return Some(repair);
        }
    }
    None
}

/// A paragraph, or a definition, which is read off the start of one: a line after it may go on with it.
fn is_paragraph_text(node: &MarkdownNode) -> bool {
    matches!(
        node,
        MarkdownNode::Paragraph(_) | MarkdownNode::Definition(_)
    )
}

/// The last block inside `node`: where a line after it would go on.
fn last_block(node: &MarkdownNode) -> &MarkdownNode {
    match node {
        MarkdownNode::Blockquote(_) | MarkdownNode::List(_) | MarkdownNode::ListItem(_) => node
            .children()
            .and_then(|children| children.last())
            .map_or(node, last_block),
        _ => node,
    }
}

/// The first block inside `node`, if it starts on the line `node` starts on.
fn first_block<'t>(node: &'t MarkdownNode, source: &str) -> &'t MarkdownNode {
    match node {
        MarkdownNode::Blockquote(_) | MarkdownNode::List(_) | MarkdownNode::ListItem(_) => {
            let first = node.children().and_then(|children| children.first());
            match (
                first,
                node.position(),
                first.and_then(MarkdownNode::position),
            ) {
                (Some(first), Some(outer), Some(inner))
                    if !source[outer.start.offset..inner.start.offset].contains(['\n', '\r']) =>
                {
                    first_block(first, source)
                }
                _ => node,
            }
        }
        _ => node,
    }
}

/// `after` starts on the very line after the one `before` ends on.
fn on_next_line(before: &MarkdownNode, after: &MarkdownNode, source: &str) -> bool {
    let (Some(before), Some(after)) = (before.position(), after.position()) else {
        return false;
    };
    let Some(between) = source.get(before.end.offset..after.start.offset) else {
        return false;
    };
    let endings = between.replace("\r\n", "\n");
    endings
        .bytes()
        .filter(|byte| matches!(byte, b'\n' | b'\r'))
        .count()
        == 1
        && endings
            .bytes()
            .all(|byte| matches!(byte, b'\n' | b'\r' | b' ' | b'\t' | b'>'))
}

fn repair_between(previous: &MarkdownNode, node: &MarkdownNode, source: &str) -> Option<Repair> {
    let bytes = source.as_bytes();
    let start = node.position()?.start.offset;
    let content = start
        + bytes[start..]
            .iter()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
    let after_paragraph = |paragraph: &MarkdownNode| {
        is_paragraph_text(paragraph) && on_next_line(paragraph, node, source)
    };
    match node {
        MarkdownNode::List(_) => {
            // The marker: a bullet, or digits and their `.` or `)`.
            let digits = bytes[content..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            let delimiter = content + digits;
            let line_end = delimiter
                + 1
                + bytes
                    .get(delimiter + 1..)?
                    .iter()
                    .take_while(|byte| !matches!(byte, b'\n' | b'\r'))
                    .count();
            let empty = source
                .get(delimiter + 1..line_end)?
                .trim_matches([' ', '\t'])
                .is_empty();
            let interrupts = !empty && (digits == 0 || &source[content..delimiter] == "1");
            if interrupts {
                return fresh_start(previous, node, source);
            }
            let after_indented_code = match previous {
                MarkdownNode::Code(code) => {
                    // Indented code holds its first line as written; fenced code holds what follows the fence.
                    let written = previous
                        .position()
                        .and_then(|p| source[p.start.offset..].lines().next());
                    written.map(|line| line.trim_matches([' ', '\t']))
                        == code
                            .value
                            .lines()
                            .next()
                            .map(|line| line.trim_matches([' ', '\t']))
                        && !code.value.is_empty()
                }
                _ => false,
            };
            if after_indented_code {
                return Some(Repair {
                    at: delimiter,
                    remove: 0,
                    insert: "\\".to_owned(),
                });
            }
            if !after_paragraph(previous) {
                return None;
            }
            // A lone `-` under a paragraph line is the underline of a heading; `=` is one that is no bullet.
            let underline = digits == 0 && bytes[content] == b'-';
            Some(Repair {
                at: delimiter,
                remove: usize::from(underline),
                insert: if underline { "=" } else { "\\" }.to_owned(),
            })
        }
        MarkdownNode::Blockquote(_) => fresh_start(previous, node, source),
        MarkdownNode::Code(_) if after_paragraph(previous) => {
            // Fenced code interrupts a paragraph and has no indentation worth the name: nothing to remove.
            let indented = content - start >= 4 || bytes[start..content].contains(&b'\t');
            indented.then_some(Repair {
                at: start,
                remove: content - start,
                insert: String::new(),
            })
        }
        MarkdownNode::Html(_) => {
            // Only a lone tag that is no block of its own cannot interrupt a paragraph.
            let rest = source.get(content..)?.strip_prefix('<')?;
            let closing = rest.starts_with('/');
            let name: String = rest
                .trim_start_matches('/')
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
                .collect::<String>()
                .to_ascii_lowercase();
            let raw = !closing && matches!(name.as_str(), "pre" | "script" | "style" | "textarea");
            if name.is_empty() || raw || HTML_INTERRUPTING_NAMES.contains(&name.as_str()) {
                return None;
            }
            if after_paragraph(previous) {
                let paragraph_end = previous.position()?.end.offset;
                return Some(Repair {
                    at: paragraph_end,
                    remove: content - paragraph_end,
                    insert: " ".to_owned(),
                });
            }
            // After a paragraph inside a block quote or list item, the tag goes into that container as an
            // HTML block of its own (micromark lets such a tag start on a lazy line). It is written there:
            // after a blank line, behind what the paragraph's first line has before its text.
            let paragraph = last_block(previous);
            if !is_paragraph_text(paragraph) || !on_next_line(paragraph, node, source) {
                return None;
            }
            let paragraph_start = paragraph.position()?.start.offset;
            let line_of = |at: usize| {
                source[..at]
                    .rfind(['\n', '\r'])
                    .map_or(0, |found| found + 1)
            };
            let prefix: String = source[line_of(paragraph_start)..paragraph_start]
                .chars()
                .map(|ch| if matches!(ch, '>' | '\t') { ch } else { ' ' })
                .collect();
            Some(Repair {
                at: line_of(start),
                remove: 0,
                insert: format!("{}\n{prefix}", prefix.trim_end_matches(' ')),
            })
        }
        MarkdownNode::Paragraph(_) => {
            // No paragraph starts with `---`: under a paragraph line that is a heading's underline, and
            // anywhere else a thematic break, as `***` is. markdown-rs reads it as text under a definition
            // and under a heading.
            let line = source.get(content..)?.lines().next()?;
            let dashes = line.bytes().filter(|byte| *byte == b'-').count();
            let rule = dashes >= 3 && line.bytes().all(|byte| matches!(byte, b'-' | b' ' | b'\t'));
            rule.then(|| Repair {
                at: content,
                remove: line.len(),
                insert: line.replace('-', "*"),
            })
        }
        _ => None,
    }
}

/// A blank line before a block quote or list that starts on the line after a paragraph line, where what
/// it opens with would otherwise be read as still interrupting that paragraph.
fn fresh_start(previous: &MarkdownNode, node: &MarkdownNode, source: &str) -> Option<Repair> {
    let paragraph = last_block(previous);
    if !is_paragraph_text(paragraph) || !on_next_line(paragraph, node, source) {
        return None;
    }
    let opening = first_block(node, source);
    if !matches!(opening, MarkdownNode::Paragraph(_)) {
        return None;
    }
    let bytes = source.as_bytes();
    let start = opening.position()?.start.offset;
    let content = start
        + bytes[start..]
            .iter()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
    let blank = bytes[..content]
        .iter()
        .rev()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count();
    let indented = blank >= 5 || bytes[content - blank..content].contains(&b'\t');
    if !indented && bytes.get(content) != Some(&b'<') {
        return None;
    }
    let node_start = node.position()?.start.offset;
    let line_start = source[..node_start]
        .rfind(['\n', '\r'])
        .map_or(0, |at| at + 1);
    Some(Repair {
        at: line_start,
        remove: 0,
        insert: "\n".to_owned(),
    })
}

/// The `identifier` micromark gives a label as written: blanks folded to one space, none at the ends,
/// case folded. markdown-rs 1.0.0 drops the first space of a label (`my ref` and `myref` are one to it),
/// so what it resolved is looked up again under this.
fn label_identifier(written: &str) -> String {
    let mut words: Vec<&str> = Vec::new();
    for (index, line) in written.split(['\n', '\r']).enumerate() {
        // A later line of a label inside a block quote starts with the quote's marker, not the label's text.
        let line = if index == 0 {
            line
        } else {
            line.trim_start_matches([' ', '\t', '>'])
        };
        words.extend(line.split([' ', '\t']).filter(|word| !word.is_empty()));
    }
    words.join(" ").to_lowercase().to_uppercase().to_lowercase()
}

/// Where the `[` that opens the label ending at the end of `source` is: a label holds no bare bracket.
fn label_start(source: &str) -> Option<usize> {
    let bytes = source.as_bytes();
    (0..bytes.len().checked_sub(1)?).rev().find(|&at| {
        bytes[at] == b'['
            && bytes[..at]
                .iter()
                .rev()
                .take_while(|byte| **byte == b'\\')
                .count()
                % 2
                == 0
    })
}

/// The identifier of a definition, read off its source `[label]: destination`.
fn definition_identifier(source: &str, fallback: &str) -> String {
    let source = source.trim_start_matches([' ', '\t']);
    let bytes = source.as_bytes();
    let mut end = 1;
    while end < bytes.len() && bytes[end] != b']' {
        end += if bytes[end] == b'\\' { 2 } else { 1 };
    }
    match source.get(1..end) {
        Some(label) if source.starts_with('[') => label_identifier(label),
        _ => fallback.to_owned(),
    }
}

/// The identifier of a reference, read off its source `[text][label]`, `[label][]` or `[label]`.
fn reference_identifier(source: &str, fallback: &str) -> String {
    let source = source.strip_prefix('!').unwrap_or(source);
    let source = source.strip_suffix("[]").unwrap_or(source);
    let label = source
        .strip_suffix(']')
        .and_then(|open| label_start(open).and_then(|start| open.get(start + 1..)));
    label.map_or_else(|| fallback.to_owned(), label_identifier)
}

/// What the original reads off `fromMarkdown(text, { mdastExtensions: [windowsPathDestinations] })`.
#[derive(Default)]
struct Rendered {
    /// `identifier -> url`, the first definition that has a url.
    definitions: HashMap<String, String>,
    /// Urls of links and images, in document order.
    links: Vec<String>,
    /// Identifiers of reference links and images, in document order.
    references: Vec<String>,
    /// Images: where they start, as JavaScript counts, and what they show.
    images: Vec<(usize, ImageSource)>,
    /// HTML nodes: where they start and end in the text (bytes), and their value.
    html: Vec<(usize, usize, String)>,
}

enum ImageSource {
    Direct(String),
    Reference(String),
}

/// Offsets as the original counts them. micromark counts UTF-16 code units and does not count a byte order
/// mark at the very start, so every offset of such a text is one less than the index into the string, and
/// the original slices the string with it all the same. markdown-rs counts bytes and is handed the text
/// without the mark, which it would otherwise read as a letter.
struct Offsets<'a> {
    /// The whole text.
    text: &'a str,
    /// The text markdown-rs parsed: `text` without a leading byte order mark.
    body: &'a str,
}

impl<'a> Offsets<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            body: text.strip_prefix('\u{feff}').unwrap_or(text),
        }
    }

    /// The offset micromark reports for the offset markdown-rs reports.
    fn reported(&self, byte: usize) -> usize {
        auth_rs::js::utf16_len(&self.body[..byte])
    }

    /// Where in `text` the original's `text.slice(offset)` cuts for a place markdown-rs reports at `byte`.
    /// `end_of_slice`: when the cut falls inside a surrogate pair, the pair stays with the slice it ends.
    fn sliced(&self, byte: usize, end_of_slice: bool) -> usize {
        let mark = self.text.len() - self.body.len();
        if mark == 0 || byte == 0 {
            return byte;
        }
        let previous = self.body[..byte]
            .chars()
            .next_back()
            .map_or(0, char::len_utf8);
        if previous == 4 && end_of_slice {
            mark + byte
        } else {
            mark + byte - previous
        }
    }
}

/// JavaScript's `\s`, which `shared/markdown-plain-paths.ts` leans on.
const JS_SPACE: &str = r"\t\n\x0B\x0C\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

/// `CODE_PATH` of `shared/markdown-plain-paths.ts`: in backticks the whole span is the path.
static CODE_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(?:/(?:[^{JS_SPACE}/][^/]*/)+[^/]+|[A-Za-z]:\\(?:[^\\]+\\?)+|\\\\[^\\]+(?:\\[^\\]+)+)$"
    ))
    .expect("static regex compiles")
});

/// `PROSE_PATH` of `shared/markdown-plain-paths.ts`: a folder and a file name with an extension.
static PROSE_PATH_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    let ext = r"\.[A-Za-z0-9]{1,10}";
    let posix_part = r"(?:[A-Za-z0-9_.@+~-]|\\[_*~.-])";
    let win_part = format!(r#"[^{JS_SPACE}\\/:*?"<>|`()\[\]]"#);
    let win_last = format!(r#"[^{JS_SPACE}\\/:*?"<>|`()\[\].]"#);
    let pattern = format!(
        r"(?<![A-Za-z0-9_.~/\\:@-])/(?:{posix_part}+/)+{posix_part}*[A-Za-z0-9_@+~-]{ext}(?![A-Za-z0-9_/\\])|(?<![A-Za-z0-9_\\/])[A-Za-z]:\\(?:{win_part}+\\)*{win_part}*{win_last}{ext}(?![A-Za-z0-9_\\])|(?<![A-Za-z0-9_\\])\\\\{win_part}+(?:\\{win_part}+)+{ext}(?![A-Za-z0-9_\\])"
    );
    FancyRegex::new(&pattern).expect("static prose path regex compiles")
});

/// `unescape(raw)` of `shared/markdown-plain-paths.ts`.
fn unescape_markdown_punct(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            out.push(bytes[i + 1] as char);
            i += 2;
        } else {
            let ch = raw[i..].chars().next().unwrap_or('\u{fffd}');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// `splitText(node, source)` of `shared/markdown-plain-paths.ts`: the paths written in one text node.
fn prose_paths(value: &str, spelled: &str, links: &mut Vec<String>) {
    let mut cursor = 0;
    for found in PROSE_PATH_RE.find_iter(spelled).flatten() {
        let spelled_path = found.as_str();
        // POSIX backslashes are Markdown escapes; Windows and UNC backslashes are the path.
        let decoded = unescape_markdown_punct(spelled_path);
        let Some(at) = value[cursor..].find(&decoded) else {
            continue;
        };
        links.push(if spelled_path.starts_with('/') {
            decoded.clone()
        } else {
            spelled_path.to_owned()
        });
        cursor += at + decoded.len();
    }
}

impl Rendered {
    /// `plain_paths`: also the paths written as plain text or in backticks (`linkPlainPaths`).
    fn of(text: &str, plain_paths: bool) -> Self {
        // Every offset below is markdown-rs's. Should one ever fall outside the text or inside a character,
        // the message links to nothing; the request is not taken down.
        std::panic::catch_unwind(|| Self::read(text, plain_paths)).unwrap_or_default()
    }

    fn read(text: &str, plain_paths: bool) -> Self {
        let mut rendered = Self::default();
        let offsets = Offsets::new(text);
        // A text that cannot be read the way the original reads it links to nothing.
        let Some(parsed) = Parsed::of(offsets.body) else {
            return rendered;
        };
        rendered.walk(&parsed.tree, 0, &parsed, &offsets, plain_paths);
        rendered
    }

    /// `floor`: where the node before this one ended, or where the node holding it starts.
    fn walk(
        &mut self,
        node: &MarkdownNode,
        floor: usize,
        parsed: &Parsed<'_>,
        offsets: &Offsets<'_>,
        plain_paths: bool,
    ) {
        let source = |position: Option<&markdown::unist::Position>| {
            position.map_or("", |p| &parsed.source[p.start.offset..p.end.offset])
        };
        match node {
            MarkdownNode::Definition(definition) => {
                let url = definition_url(
                    source(definition.position.as_ref()),
                    &without_nul(&definition.url),
                );
                let identifier = definition_identifier(
                    source(definition.position.as_ref()),
                    &definition.identifier,
                );
                if !identifier.is_empty() && !url.is_empty() {
                    self.definitions.entry(identifier).or_insert(url);
                }
            }
            MarkdownNode::Link(link) => {
                let own = source(link.position.as_ref());
                // `<scheme:...>` is its own destination and knows no escapes.
                let url = if own.starts_with('[') {
                    let start = link.position.as_ref().map_or(0, |p| p.start.offset);
                    let label_end = link
                        .children
                        .last()
                        .and_then(MarkdownNode::position)
                        .map_or(1, |p| p.end.offset.saturating_sub(start));
                    resource_url(
                        own,
                        Some(label_end.min(own.len())),
                        &without_nul(&link.url),
                        link.title.as_deref(),
                    )
                } else {
                    without_nul(&link.url).into_owned()
                };
                if !url.is_empty() {
                    self.links.push(url);
                }
                // `linkPlainPaths` leaves what a link holds alone.
                self.walk_children(node, parsed, offsets, false);
            }
            MarkdownNode::Image(image) => {
                let own = source(image.position.as_ref());
                let url = resource_url(own, None, &without_nul(&image.url), image.title.as_deref());
                if !url.is_empty() {
                    if let Some(position) = &image.position {
                        self.images.push((
                            offsets.reported(parsed.original(position.start.offset)),
                            ImageSource::Direct(url.clone()),
                        ));
                    }
                    self.links.push(url);
                }
            }
            MarkdownNode::LinkReference(reference) => {
                let identifier = reference_identifier(
                    source(reference.position.as_ref()),
                    &reference.identifier,
                );
                if !identifier.is_empty() {
                    self.references.push(identifier);
                }
                self.walk_children(node, parsed, offsets, false);
            }
            MarkdownNode::ImageReference(reference) => {
                let identifier = reference_identifier(
                    source(reference.position.as_ref()),
                    &reference.identifier,
                );
                if !identifier.is_empty() {
                    if let Some(position) = &reference.position {
                        self.images.push((
                            offsets.reported(parsed.original(position.start.offset)),
                            ImageSource::Reference(identifier.clone()),
                        ));
                    }
                    self.references.push(identifier);
                }
            }
            MarkdownNode::Html(html) => {
                if let Some(position) = &html.position {
                    self.html.push((
                        parsed.original(position.start.offset),
                        parsed.original(position.end.offset),
                        without_nul(&html.value).into_owned(),
                    ));
                }
            }
            MarkdownNode::InlineCode(code) => {
                if plain_paths {
                    let value = without_nul(&code.value);
                    let path = auth_rs::js::trim(&value);
                    if CODE_PATH_RE.is_match(path) {
                        self.links.push(path.to_owned());
                    }
                }
            }
            MarkdownNode::Text(prose) => {
                if plain_paths && let Some(position) = &prose.position {
                    // markdown-rs starts a text that opens with `\*` at the `*`; micromark at the backslash.
                    let mut start = position.start.offset;
                    if start > floor && parsed.source.as_bytes()[start - 1] == b'\\' {
                        start -= 1;
                    }
                    let start = offsets.sliced(parsed.original(start), false);
                    let end = offsets.sliced(parsed.original(position.end.offset), true);
                    prose_paths(
                        &without_nul(&prose.value),
                        &offsets.text[start..end.max(start)],
                        &mut self.links,
                    );
                }
            }
            _ => self.walk_children(node, parsed, offsets, plain_paths),
        }
    }

    fn walk_children(
        &mut self,
        node: &MarkdownNode,
        parsed: &Parsed<'_>,
        offsets: &Offsets<'_>,
        plain_paths: bool,
    ) {
        let mut floor = node.position().map_or(0, |p| p.start.offset);
        for child in node.children().map_or(&[][..], Vec::as_slice) {
            self.walk(child, floor, parsed, offsets, plain_paths);
            floor = child.position().map_or(floor, |p| p.end.offset);
        }
    }

    /// `renderedMarkdownTargets`: what links and images point at, then what the references resolve to.
    fn targets(&self) -> Vec<&str> {
        let resolved = self
            .references
            .iter()
            .filter_map(|identifier| self.definitions.get(identifier));
        self.links
            .iter()
            .chain(resolved)
            .map(String::as_str)
            .collect()
    }
}

/// `messageFileTargets(text)` (`server/message-file.ts:193-197`).
pub fn message_file_targets(text: &str) -> Vec<String> {
    let rendered = Rendered::of(text, false);
    let mut out: Vec<String> = Vec::new();
    for target in rendered.targets() {
        let local = !target.starts_with('#')
            && !target.starts_with("//")
            && (DRIVE_RE.is_match(target)
                || target
                    .get(..5)
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
                || !SCHEME_RE.is_match(target));
        if local && !out.iter().any(|seen| seen == target) {
            out.push(target.to_owned());
        }
    }
    out
}

/// Every image of `text`: the offset the original reports for it and the file it shows. Where two share an
/// offset the later one counts, as in the original's walk.
fn image_targets(text: &str) -> Vec<(usize, String)> {
    let rendered = Rendered::of(text, false);
    let mut direct = Vec::new();
    let mut referenced = Vec::new();
    for (offset, image) in &rendered.images {
        match image {
            ImageSource::Direct(url) => direct.push((*offset, url.clone())),
            ImageSource::Reference(identifier) => referenced.push((*offset, identifier)),
        }
    }
    // A direct image wins over a reference at the same offset; an unresolved reference answers nothing.
    let mut out: Vec<(usize, String)> = Vec::new();
    for (offset, identifier) in referenced {
        if direct.iter().any(|(at, _)| *at == offset) {
            continue;
        }
        out.retain(|(at, _)| *at != offset);
        if let Some(url) = rendered.definitions.get(identifier) {
            out.push((offset, url.clone()));
        }
    }
    out.extend(direct);
    out
}

/// `messageImageTargetAt(text, sourceOffset)` (`server/message-file.ts:200-221`). The offset is the one the
/// original's parser reports: UTF-16 code units from the start of the text.
pub fn message_image_target_at(text: &str, source_offset: usize) -> Option<String> {
    image_targets(text)
        .into_iter()
        .rev()
        .find(|(offset, _)| *offset == source_offset)
        .map(|(_, target)| target)
}

/// `messageReferencesFile(text, requested)` (`server/message-file.ts:224-239`).
pub fn message_references_file(text: &str, requested: &str) -> bool {
    let Ok(wanted) = referenced_path_identity(requested, true) else {
        return false;
    };
    Rendered::of(text, true)
        .targets()
        .into_iter()
        .any(|target| referenced_path_identity(target, false).is_ok_and(|id| id == wanted))
}

/// `messageAttachmentName(text, requested)` (`server/message-file.ts:296-328`).
pub fn message_attachment_name(text: &str, requested: &str) -> Option<String> {
    let wanted = referenced_path_identity(requested, true).ok()?;
    let html = Rendered::of(text, false).html;
    std::panic::catch_unwind(|| attachment_name_among(text, &html, &wanted)).unwrap_or_default()
}

/// The first HTML node that is a transport tag alone on its line and names the wanted file.
fn attachment_name_among(
    text: &str,
    html: &[(usize, usize, String)],
    wanted: &str,
) -> Option<String> {
    let offsets = Offsets::new(text);
    for (start, end, value) in html {
        // Only a tag alone on its line: what stands before and after it there is blank.
        let start = offsets.sliced(*start, true);
        let end = offsets.sliced(*end, false);
        let line_start = text[..start].rfind('\n').map_or(0, |at| at + 1);
        let line_end = text[end..].find('\n').map_or(text.len(), |at| end + at);
        if !auth_rs::js::trim(&text[line_start..start]).is_empty()
            || !auth_rs::js::trim(&text[end..line_end]).is_empty()
        {
            continue;
        }
        let Some(caps) = ATTACHED_TAG_RE.captures(value) else {
            continue;
        };
        let path = decode_attachment_attribute(&caps[1]);
        if referenced_path_identity(&path, true).is_ok_and(|id| id == wanted) {
            let display = match caps.get(2).filter(|name| !name.as_str().is_empty()) {
                Some(name) => decode_attachment_attribute(name.as_str()),
                None => path,
            };
            return Some(safe_display_name(&display));
        }
    }
    None
}

/// `mimeFor(path)` (`server/message-file.ts:335-381`).
pub fn mime_for(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("md") => "text/markdown; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("csv") => "text/csv; charset=utf-8",
        Some("tsv") => "text/tab-separated-values; charset=utf-8",
        Some("json") => "application/json",
        Some("pdf") => "application/pdf",
        Some("rtf") => "application/rtf",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("mp4") => "video/mp4",
        Some("m4v") => "video/x-m4v",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        Some("aac") => "audio/aac",
        Some("wav") => "audio/wav",
        Some("ogg" | "oga") => "audio/ogg",
        Some("opus") => "audio/opus",
        Some("flac") => "audio/flac",
        Some("doc") => "application/msword",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xls") => "application/vnd.ms-excel",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("ppt") => "application/vnd.ms-powerpoint",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("odt") => "application/vnd.oasis.opendocument.text",
        Some("ods") => "application/vnd.oasis.opendocument.spreadsheet",
        Some("odp") => "application/vnd.oasis.opendocument.presentation",
        Some("zip") => "application/zip",
        Some("rar") => "application/vnd.rar",
        Some("7z") => "application/x-7z-compressed",
        Some("tar") => "application/x-tar",
        Some("gz") => "application/gzip",
        Some("tgz") => "application/x-compressed-tar",
        Some("bz2") => "application/x-bzip2",
        Some("xz") => "application/x-xz",
        _ => "application/octet-stream",
    }
}

pub fn is_streamable_media_mime(mime: &str) -> bool {
    STREAMABLE_MEDIA_MIMES.contains(&mime)
}

fn contained_by(root: &Path, candidate: &Path) -> bool {
    candidate.strip_prefix(root).is_ok()
}

fn lexical_join(base: Option<&Path>, rel: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let iter = base
        .into_iter()
        .flat_map(Path::components)
        .chain(rel.components());
    for comp in iter {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonical_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in roots {
        if let Ok(canon) = fs::canonicalize(root)
            && fs::metadata(&canon).is_ok_and(|m| m.is_dir())
            && !out.contains(&canon)
        {
            out.push(canon);
        }
    }
    out
}

/// `open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)`. This crate does not depend on `libc`, so the two flags
/// are written out, per system and, on Linux, per architecture: Linux numbers them differently on each.
/// An architecture not listed does not build, rather than open without `O_NOFOLLOW`.
fn open_nofollow_nonblock(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NOFOLLOW 0x0100, O_NONBLOCK 0x0004: Darwin and the BSDs, on every architecture.
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        const FLAGS: i32 = 0x0100 | 0x0004;
        // O_NOFOLLOW 0o400000, O_NONBLOCK 0o4000: Linux's generic numbering (x86, x86_64, riscv, loongarch, s390x).
        #[cfg(all(
            target_os = "linux",
            any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv32",
                target_arch = "riscv64",
                target_arch = "loongarch64",
                target_arch = "s390x"
            )
        ))]
        const FLAGS: i32 = 0o400000 | 0o4000;
        // O_NOFOLLOW 0o100000, O_NONBLOCK 0o4000: Linux on arm, aarch64 and powerpc, where 0o400000 is
        // O_LARGEFILE (arm, aarch64) or O_DIRECT's neighbour and not O_NOFOLLOW.
        #[cfg(all(
            target_os = "linux",
            any(
                target_arch = "arm",
                target_arch = "aarch64",
                target_arch = "powerpc",
                target_arch = "powerpc64"
            )
        ))]
        const FLAGS: i32 = 0o100000 | 0o4000;
        #[cfg(all(
            target_os = "linux",
            not(any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv32",
                target_arch = "riscv64",
                target_arch = "loongarch64",
                target_arch = "s390x",
                target_arch = "arm",
                target_arch = "aarch64",
                target_arch = "powerpc",
                target_arch = "powerpc64"
            ))
        ))]
        compile_error!(
            "message_file.rs: add this Linux architecture's O_NOFOLLOW and O_NONBLOCK to open_nofollow_nonblock"
        );
        // Any other Unix: no flag is known here, and the checks before and after the open still stand.
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
            target_os = "linux"
        )))]
        const FLAGS: i32 = 0;
        opts.custom_flags(FLAGS);
    }
    opts.open(path)
}

/// `openMessageFile(href, roots, maxBytes)` (`server/message-file.ts:384-453`).
pub fn open_message_file(
    href: &str,
    roots: &[PathBuf],
    max_bytes: u64,
) -> Result<OpenedMessageFile, MessageFileError> {
    let requested = referenced_path(href, false, true)?;
    let canon_roots = canonical_roots(roots);
    if canon_roots.is_empty() {
        return Err(MessageFileError::new(404, "the linked file is unavailable"));
    }

    let req_path = Path::new(&requested);
    let mut candidates = Vec::new();
    if req_path.is_absolute() {
        candidates.push(lexical_join(None, req_path));
    } else {
        for root in &canon_roots {
            let joined = lexical_join(Some(root), req_path);
            if !candidates.contains(&joined) {
                candidates.push(joined);
            }
        }
    }

    let mut saw_outside_root = false;
    for candidate in candidates {
        let Ok(canonical_before) = fs::canonicalize(&candidate) else {
            continue;
        };
        let Some(root) = canon_roots
            .iter()
            .find(|allowed| contained_by(allowed, &canonical_before))
        else {
            saw_outside_root = true;
            continue;
        };
        if in_secret_folder(&canonical_before.to_string_lossy()) {
            return Err(MessageFileError::with_code(
                403,
                SECRET_FILE_REFUSAL,
                "secret_file",
            ));
        }

        let file = match open_nofollow_nonblock(&canonical_before) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let Ok(opened) = file.metadata() else {
            continue;
        };
        if opened.is_dir() {
            return Err(MessageFileError::with_code(
                400,
                "the link points to a folder, not a file",
                "directory",
            ));
        }
        if !opened.is_file() {
            return Err(MessageFileError::new(
                400,
                "the link does not point to a regular file",
            ));
        }
        if opened.len() > max_bytes {
            return Err(file_too_large(opened.len(), max_bytes, &canonical_before));
        }

        let Ok(canonical_after) = fs::canonicalize(&candidate) else {
            continue;
        };
        if !contained_by(root, &canonical_after) {
            return Err(outside_workspace());
        }
        if in_secret_folder(&canonical_after.to_string_lossy()) {
            return Err(MessageFileError::with_code(
                403,
                SECRET_FILE_REFUSAL,
                "secret_file",
            ));
        }
        let Ok(after) = fs::metadata(&canonical_after) else {
            continue;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if opened.dev() != after.dev() || opened.ino() != after.ino() {
                return Err(MessageFileError::new(
                    409,
                    "the linked file changed while it was being opened",
                ));
            }
        }

        let name = canonical_after
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download")
            .to_owned();
        let mime = mime_for(&canonical_after);
        return Ok(OpenedMessageFile {
            file,
            bytes: opened.len(),
            name,
            mime,
            path: canonical_after,
        });
    }

    if saw_outside_root {
        Err(outside_workspace())
    } else {
        Err(MessageFileError::new(404, "the linked file is unavailable"))
    }
}

fn read_message_folder(
    href: &str,
    roots: &[PathBuf],
) -> Result<(MessageFolderListing, PathBuf), MessageFileError> {
    let requested = referenced_path(href, false, true)?;
    let canon_roots = canonical_roots(roots);
    if canon_roots.is_empty() {
        return Err(MessageFileError::new(
            404,
            "the linked folder is unavailable",
        ));
    }

    let req_path = Path::new(&requested);
    let mut candidates = Vec::new();
    if req_path.is_absolute() {
        candidates.push(lexical_join(None, req_path));
    } else {
        for root in &canon_roots {
            let joined = lexical_join(Some(root), req_path);
            if !candidates.contains(&joined) {
                candidates.push(joined);
            }
        }
    }

    let mut saw_outside_root = false;
    for candidate in candidates {
        let Ok(folder) = fs::canonicalize(&candidate) else {
            continue;
        };
        let Some(root) = canon_roots
            .iter()
            .find(|allowed| contained_by(allowed, &folder))
        else {
            saw_outside_root = true;
            continue;
        };
        if in_secret_folder(&folder.to_string_lossy()) {
            return Err(MessageFileError::with_code(
                403,
                SECRET_FILE_REFUSAL,
                "secret_file",
            ));
        }
        if !fs::metadata(&folder).is_ok_and(|m| m.is_dir()) {
            return Err(MessageFileError::new(
                400,
                "the link does not point to a folder",
            ));
        }

        let mut names: Vec<String> = fs::read_dir(&folder)
            .map_err(|_| MessageFileError::new(404, "the linked folder is unavailable"))?
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        sort_folder_names(&mut names);

        let mut entries = Vec::new();
        let mut truncated = false;
        for name in names {
            let child = folder.join(&name);
            let Ok(own) = fs::symlink_metadata(&child) else {
                continue;
            };
            if !own.is_file() && !own.file_type().is_symlink() {
                continue;
            }
            let Ok(target) = fs::canonicalize(&child) else {
                continue;
            };
            if !contained_by(root, &target) || in_secret_folder(&target.to_string_lossy()) {
                continue;
            }
            let Ok(info) = fs::metadata(&target) else {
                continue;
            };
            if !info.is_file() {
                continue;
            }
            if entries.len() >= MESSAGE_FOLDER_MAX_ENTRIES {
                truncated = true;
                break;
            }
            entries.push(MessageFolderEntry {
                name,
                bytes: info.len(),
                mime: mime_for(&target),
            });
        }

        let name = folder
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_owned();
        return Ok((
            MessageFolderListing {
                name,
                entries,
                truncated,
            },
            folder,
        ));
    }

    if saw_outside_root {
        Err(outside_workspace())
    } else {
        Err(MessageFileError::new(
            404,
            "the linked folder is unavailable",
        ))
    }
}

pub fn list_message_folder(
    href: &str,
    roots: &[PathBuf],
) -> Result<MessageFolderListing, MessageFileError> {
    read_message_folder(href, roots).map(|(listing, _)| listing)
}

pub fn open_message_folder_entry(
    href: &str,
    entry: &str,
    roots: &[PathBuf],
    max_bytes: u64,
) -> Result<OpenedMessageFile, MessageFileError> {
    let (listing, folder_path) = read_message_folder(href, roots)?;
    if !listing.entries.iter().any(|listed| listed.name == entry) {
        return Err(MessageFileError::new(404, "the linked file is unavailable"));
    }
    let child = folder_path.join(entry);
    let url = Url::from_file_path(&child)
        .map_err(|_| MessageFileError::new(404, "the linked file is unavailable"))?;
    open_message_file(url.as_str(), roots, max_bytes)
}

/// `messageFolderEntryName(value)` (`server/message-file.ts:584-588`).
pub fn message_folder_entry_name(value: &Value) -> Option<String> {
    let raw = value.as_str()?;
    if raw.is_empty()
        || raw.encode_utf16().count() > 255
        || raw == "."
        || raw == ".."
        || raw.contains(['\\', '/', '\0'])
    {
        return None;
    }
    Some(raw.to_owned())
}

fn encode_rfc5987(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `messageFileDisposition(name, type)` (`server/message-file.ts:590-601`).
pub fn message_file_disposition(name: &str, kind: &str) -> String {
    let safe_name = safe_display_name(name);
    // One `_` for each UTF-16 code unit the original's `/[^\x20-\x7e]/g` replaces, then its first 180.
    let mut replaced = String::new();
    for ch in safe_name.nfkd() {
        if matches!(ch, ' '..='~') && !matches!(ch, '"' | '\\') {
            replaced.push(ch);
        } else {
            replaced.extend(std::iter::repeat_n('_', ch.len_utf16()));
        }
    }
    replaced.truncate(180);
    let fallback = if replaced.is_empty() {
        "download".to_owned()
    } else {
        replaced
    };
    let encoded = encode_rfc5987(&safe_name);
    format!("{kind}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

/// `messageFileDownloadName(displayName, canonicalName)` (`server/message-file.ts:604-614`).
pub fn message_file_download_name(display_name: Option<&str>, canonical_name: &str) -> String {
    let canonical = safe_display_name(canonical_name);
    let Some(raw_display) = display_name.filter(|s| !s.is_empty()) else {
        return canonical;
    };
    let display = safe_display_name(raw_display);
    let actual_ext = path_extname(&canonical);
    if actual_ext.is_empty() {
        return canonical;
    }
    let display_ext = path_extname(&display);
    if display_ext.to_lowercase() == actual_ext.to_lowercase() {
        return display;
    }
    let stem = if !display_ext.is_empty() {
        &display[..display.len() - display_ext.len()]
    } else {
        &display
    };
    let stem = if stem.is_empty() { "download" } else { stem };
    safe_display_name(&format!("{stem}{actual_ext}"))
}

#[derive(Debug, Clone)]
pub struct DeliveredCopy {
    pub path: String,
    pub name: Option<String>,
}

/// `sourceFileLink(path)` (`server/bot-attachment.ts:34`).
fn source_file_link(path: &str) -> String {
    // `get`, not a slice: byte 5 of a path that starts with Hangul is inside a character.
    if path
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
    {
        return path.to_owned();
    }
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3F"),
            '#' => out.push_str("%23"),
            other => out.push(other),
        }
    }
    out
}

/// `deliveredCopy(messages, reply, name, href)` (`server/bot-attachment.ts:208-244`).
pub fn delivered_copy(
    messages: &[Obj],
    reply: &Obj,
    name: &str,
    href: Option<&str>,
) -> Option<DeliveredCopy> {
    let by_id: HashMap<&str, &Obj> = messages
        .iter()
        .filter_map(|m| Some((m.get("id")?.as_str()?, m)))
        .collect();
    let author = reply
        .get("from")
        .and_then(|v| v.get("botId"))
        .and_then(Value::as_str);
    let wanted = href.and_then(|h| referenced_path_identity(h, true).ok());

    let mut in_scope: Vec<&Obj> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut current = Some(reply);
    while let Some(msg) = current {
        if msg.get("role").and_then(Value::as_str) != Some("bot") {
            break;
        }
        if let Some(id) = msg.get("id").and_then(Value::as_str)
            && !seen.insert(id)
        {
            break;
        }
        let msg_author = msg
            .get("from")
            .and_then(|v| v.get("botId"))
            .and_then(Value::as_str);
        if msg_author == author
            && let Some(attachments) = msg.get("attachments").and_then(Value::as_array)
        {
            for att in attachments {
                let Some(att_obj) = att.as_object() else {
                    continue;
                };
                if att_obj.get("kind").and_then(Value::as_str) == Some("audio") {
                    continue;
                }
                in_scope.push(att_obj);
            }
        }
        current = msg
            .get("parentId")
            .and_then(Value::as_str)
            .and_then(|pid| by_id.get(pid).copied());
    }

    if let Some(wanted_id) = wanted {
        let by_source: Vec<&Obj> = in_scope
            .iter()
            .copied()
            .filter(|att| {
                let Some(source) = att.get("source").and_then(Value::as_str) else {
                    return false;
                };
                referenced_path_identity(&source_file_link(source), true)
                    .is_ok_and(|id| id == wanted_id)
            })
            .collect();
        if by_source.len() > 1 {
            return None;
        }
        if let Some(found) = by_source.first() {
            return Some(DeliveredCopy {
                path: found.get("path")?.as_str()?.to_owned(),
                name: found.get("name").and_then(Value::as_str).map(str::to_owned),
            });
        }
    }

    let by_name: Vec<&Obj> = in_scope
        .iter()
        .copied()
        .filter(|att| att.get("name").and_then(Value::as_str) == Some(name))
        .collect();
    if by_name.len() == 1 {
        let found = by_name[0];
        return Some(DeliveredCopy {
            path: found.get("path")?.as_str()?.to_owned(),
            name: found.get("name").and_then(Value::as_str).map(str::to_owned),
        });
    }
    None
}

/// `cappedMediaRange(range)` (`server/message-media-links.ts:22-24`).
pub fn capped_media_range(range: AudioRange) -> AudioRange {
    match range {
        AudioRange::Range { start, end } => AudioRange::Range {
            start,
            end: end.min(start.saturating_add(MESSAGE_MEDIA_RANGE_MAX_BYTES - 1)),
        },
        other => other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageMediaGrant {
    pub thread_id: String,
    pub message_id: String,
    pub path: String,
    pub entry: Option<String>,
}

struct StoredGrant {
    grant: MessageMediaGrant,
    viewer: String,
    idle_until: u64,
    expires_at: u64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn base64url_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | (bytes[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    match bytes.len() - i {
        1 => {
            let n = (bytes[i] as u32) << 16;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
        }
        2 => {
            let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8);
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        }
        _ => {}
    }
    out
}

/// Decodes Base64 tolerating whitespace/URL-safe chars identically to Node `Buffer.from(s, "base64")`.
pub fn decode_base64_lenient(input: &str) -> Vec<u8> {
    let mut vals = Vec::with_capacity(input.len());
    for byte in input.bytes() {
        let v = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        vals.push(v);
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut i = 0;
    while i + 4 <= vals.len() {
        let n = ((vals[i] as u32) << 18)
            | ((vals[i + 1] as u32) << 12)
            | ((vals[i + 2] as u32) << 6)
            | (vals[i + 3] as u32);
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
        out.push((n & 0xff) as u8);
        i += 4;
    }
    match vals.len() - i {
        2 => {
            let n = ((vals[i] as u32) << 18) | ((vals[i + 1] as u32) << 12);
            out.push(((n >> 16) & 0xff) as u8);
        }
        3 => {
            let n = ((vals[i] as u32) << 18)
                | ((vals[i + 1] as u32) << 12)
                | ((vals[i + 2] as u32) << 6);
            out.push(((n >> 16) & 0xff) as u8);
            out.push(((n >> 8) & 0xff) as u8);
        }
        _ => {}
    }
    out
}

/// `MessageMediaLinks` (`server/message-media-links.ts:45-87`).
#[derive(Default)]
pub struct MessageMediaLinks {
    order: VecDeque<String>,
    grants: HashMap<String, StoredGrant>,
}

impl MessageMediaLinks {
    /// `issue(grant, auth)`. The original throws when the system has no randomness; this signature cannot
    /// say so, so it answers an empty id that stands for no grant: nothing is stored and no request can
    /// redeem it. [`Self::try_issue`] says it outright.
    pub fn issue(&mut self, grant: MessageMediaGrant, viewer: &str) -> String {
        self.issue_at(grant, viewer, now_ms())
    }

    pub fn issue_at(&mut self, grant: MessageMediaGrant, viewer: &str, now: u64) -> String {
        self.try_issue_at(grant, viewer, now).unwrap_or_default()
    }

    /// `issue(grant, auth)`, with the failure of the system's randomness as an error instead of a link.
    pub fn try_issue(&mut self, grant: MessageMediaGrant, viewer: &str) -> Result<String, String> {
        self.try_issue_at(grant, viewer, now_ms())
    }

    pub fn try_issue_at(
        &mut self,
        grant: MessageMediaGrant,
        viewer: &str,
        now: u64,
    ) -> Result<String, String> {
        self.issue_with(grant, viewer, now, &mut auth_rs::system_entropy())
    }

    fn issue_with(
        &mut self,
        grant: MessageMediaGrant,
        viewer: &str,
        now: u64,
        entropy: &mut auth_rs::Entropy,
    ) -> Result<String, String> {
        // The id is the whole secret: without 32 random bytes there is no link, never a guessable one.
        let mut raw = [0u8; 32];
        entropy(&mut raw)?;
        let id = base64url_encode(&raw);
        self.prune_at(now);
        while self.grants.len() >= MESSAGE_MEDIA_MAX_LINKS {
            if let Some(oldest) = self.order.pop_front() {
                self.grants.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(id.clone());
        self.grants.insert(
            id.clone(),
            StoredGrant {
                grant,
                viewer: viewer.to_owned(),
                idle_until: now.saturating_add(MESSAGE_MEDIA_IDLE_MS),
                expires_at: now.saturating_add(MESSAGE_MEDIA_MAX_AGE_MS),
            },
        );
        Ok(id)
    }

    pub fn use_grant(
        &mut self,
        id: &str,
        thread_id: &str,
        message_id: &str,
        viewer: &str,
    ) -> Option<MessageMediaGrant> {
        self.use_grant_at(id, thread_id, message_id, viewer, now_ms())
    }

    pub fn use_grant_at(
        &mut self,
        id: &str,
        thread_id: &str,
        message_id: &str,
        viewer: &str,
        now: u64,
    ) -> Option<MessageMediaGrant> {
        let live = self
            .grants
            .get(id)
            .is_some_and(|s| now < s.idle_until && now < s.expires_at);
        if !live {
            self.grants.remove(id);
            return None;
        }
        let stored = self.grants.get_mut(id)?;
        if stored.grant.thread_id != thread_id
            || stored.grant.message_id != message_id
            || stored.viewer != viewer
        {
            return None;
        }
        stored.idle_until = now.saturating_add(MESSAGE_MEDIA_IDLE_MS);
        Some(stored.grant.clone())
    }

    fn prune_at(&mut self, now: u64) {
        self.grants
            .retain(|_, stored| now < stored.idle_until && now < stored.expires_at);
        self.order.retain(|id| self.grants.contains_key(id));
    }
}

pub fn folder_listing_json(listing: &MessageFolderListing) -> Value {
    let entries: Vec<Value> = listing
        .entries
        .iter()
        .map(|e| json!({ "name": e.name, "bytes": e.bytes, "mime": e.mime }))
        .collect();
    json!({
        "name": listing.name,
        "entries": entries,
        "truncated": listing.truncated,
    })
}

/// `names.sort((a, b) => a.localeCompare(b))`: stable, so names the collation does not tell apart keep
/// the order the folder gave them, as in the original.
fn sort_folder_names(names: &mut [String]) {
    names.sort_by_cached_key(|name| collation::sort_key(name));
}

/// `a.localeCompare(b)` over the root collation [`collation`] covers.
pub fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    collation::sort_key(a).cmp(&collation::sort_key(b))
}

mod collation;
mod collation_table;

#[cfg(test)]
mod tests;
