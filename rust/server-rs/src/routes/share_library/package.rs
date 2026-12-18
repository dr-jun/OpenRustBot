//! Package format (`shared/package-format.ts`), skill side-file admission (`shared/skill-files.ts`),
//! legacy team manifest (`server/team-manifest.ts`), template details (`shared/share-details.ts`),
//! and team package export (`server/package-export.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use regex::Regex;
use serde_json::{Map, Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::js::{Obj, get_str, slice_utf16, trim, truthy, utf16_len};
use crate::profile::fits_on_one_line;
use crate::redact::{holds_credential, redact_secrets_in_text};
use crate::skills::{is_skill_name, parse_skill_md};

use super::yaml::parse_yaml;

pub(super) const PACKAGE_FORMAT: &str = "openmaus.package";
pub(super) const PACKAGE_VERSION: i64 = 3;
pub(super) const PACKAGE_V2_VERSION: i64 = 2;
pub(super) const PACKAGE_V1_VERSION: i64 = 1;
pub(super) const PACKAGE_V2_MAX_SKILLS: usize = 60;
pub(super) const PACKAGE_V1_MAX_SKILLS: usize = 20;
pub(super) const PACKAGE_MAX_BYTES: usize = 4 * 1024 * 1024;
pub(super) const PACKAGE_MAX_SKILLS: usize = 120;
pub(super) const AGENT_MAX_SKILLS: usize = 30;
pub(super) const PACKAGE_MAX_PRESETS: usize = 20;
pub(super) const PACKAGE_MAX_CONNECTIONS: usize = 20;
pub(super) const AVATAR_MAX_BYTES: usize = 64 * 1024;
pub(super) const SEED_FILE_MAX_BYTES: usize = 256 * 1024;
pub(super) const SEED_MAX_FILES: usize = 100;
pub(super) const SEED_MAX_BYTES: usize = 1024 * 1024;
pub(super) const TEAM_BRIEF_MAX_BYTES: usize = 24_000;
pub(super) const RELEASE_NOTES_MAX: usize = 4_000;
pub(super) const SOUL_MAX_BYTES: usize = 24_000;
pub(super) const SKILL_FILE_MAX_BYTES: usize = 256 * 1024;
pub(super) const BOTMRR_MARKDOWN_VERSION: i64 = 1;
pub(super) const BOTMRR_FOLDER_VERSION: i64 = 2;
const BOTMRR_MARKDOWN_MAX_BYTES: usize = 1_000_000;
const MAX_DATE_MS: i64 = 8_640_000_000_000_000;
const TEAM_MANIFEST_FORMAT: &str = "openmaus.team";
const MAX_TEAM_MEMBERS: usize = 200;

pub(super) const NEWER_PACKAGE_MESSAGE: &str =
    "This file was made by a newer OpenMausBot. Update the app, then import it again.";

pub(super) const SKILL_FILE_LIMIT_FILES: usize = 30;
pub(super) const SKILL_FILE_LIMIT_FILE_BYTES: usize = 128 * 1024;
pub(super) const SKILL_FILE_LIMIT_BYTES: usize = 512 * 1024;
pub(super) const SKILL_FILE_LIMIT_DEPTH: usize = 6;
pub(super) const SKILL_FILE_LIMIT_SEGMENT_BYTES: usize = 120;

pub(super) const MAUS_COLOR_NAMES: &[&str] = &[
    "green", "blue", "red", "orange", "purple", "cyan", "pink", "yellow", "teal", "coral",
    "silver", "chrome",
];

pub(super) const TOOL_GROUPS: &[&str] = &["meetings", "data", "pages", "images", "email"];

pub(super) const BOT_BODY_IDS: &[&str] = &[
    "cursor", "blob", "circle", "squircle", "capsule", "drop", "shield", "hexagon", "diamond",
    "star", "pumpkin", "ghost", "witch", "bat", "cat", "skull", "monster", "mummy", "vampire",
    "spider", "rocket", "anaar", "chakri", "sparkler", "bomb", "laddu", "chakli", "jalebi",
    "katli", "karanji",
];

pub(super) fn bot_body_id(value: Option<&str>) -> &'static str {
    let Some(v) = value else {
        return "cursor";
    };
    BOT_BODY_IDS
        .iter()
        .copied()
        .find(|&id| id == v)
        .unwrap_or("cursor")
}

pub(super) fn is_tool_group(value: &str) -> bool {
    TOOL_GROUPS.contains(&value)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PackageErrorCode {
    NotAPackage,
    UnsupportedVersion,
    NewerVersion,
    Invalid,
    TooLarge,
}

#[derive(Debug, Clone)]
pub(super) struct PackageFormatError {
    pub(super) code: PackageErrorCode,
    pub(super) message: String,
}

impl PackageFormatError {
    pub(super) fn new(code: PackageErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(super) fn invalid(message: impl Into<String>) -> Self {
        Self::new(PackageErrorCode::Invalid, message)
    }

    pub(super) fn status(&self) -> u16 {
        if self.code == PackageErrorCode::TooLarge {
            413
        } else {
            400
        }
    }
}

/// Cuts to `max` UTF-16 code units without splitting a surrogate pair (`shared/import-name.ts:2-5`).
pub(super) fn cut_utf16(value: &str, max: usize) -> String {
    let mut units = 0usize;
    let mut end = 0usize;
    for (idx, ch) in value.char_indices() {
        let len = ch.len_utf16();
        if units + len > max {
            break;
        }
        units += len;
        end = idx + ch.len_utf8();
    }
    value[..end].to_owned()
}

/// `takeImportName` (`shared/import-name.ts:8-17`).
pub(super) fn take_import_name(value: &str, taken: &mut HashSet<String>, max_len: usize) -> String {
    let base = cut_utf16(trim(value), max_len);
    let mut name = base.clone();
    let mut n = 2usize;
    while taken.contains(&name.to_lowercase()) {
        let suffix = format!(" {n}");
        let prefix = cut_utf16(&base, max_len.saturating_sub(suffix.len()));
        name = format!("{}{suffix}", prefix.trim_end());
        n += 1;
    }
    taken.insert(name.to_lowercase());
    name
}

/// `portableKey` / `slugOf` (`server/package-export.ts:37-49`, `server/share.ts:101`).
pub(super) fn slug_of(value: &str, fallback: &str) -> String {
    let stripped: String = value
        .nfkd()
        .filter(|&c| !('\u{0300}'..='\u{036f}').contains(&c))
        .collect();
    let lower = stripped.to_lowercase();
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    let sliced = &trimmed[..trimmed.len().min(48)];
    if sliced.is_empty() {
        fallback.to_owned()
    } else {
        sliced.to_owned()
    }
}

pub(super) fn portable_key(value: &str, fallback: &str, used: &mut HashSet<String>) -> String {
    let stem = slug_of(value, fallback);
    let mut key = stem.clone();
    let mut suffix = 2usize;
    while used.contains(&key) {
        key = format!("{stem}-{suffix}");
        suffix += 1;
    }
    used.insert(key.clone());
    key
}

/// Canonical JSON with keys sorted by UTF-16 code units (`shared/package-format.ts:554-562`).
pub(super) fn canonical_json(value: &Value) -> String {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let ek = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_owned());
                    format!("{ek}:{}", canonical_json(&map[k]))
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

pub(super) fn package_bytes(value: &Value) -> usize {
    canonical_json(value).len()
}

pub(super) fn decode_base64_js(value: &str) -> Option<Vec<u8>> {
    // JS `atob` ignores ASCII whitespace and accepts standard base64 with optional padding.
    let clean: String = value
        .chars()
        .filter(|c| !matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c'))
        .collect();
    if clean.len() % 4 == 1 {
        return None;
    }
    let padded = match clean.len() % 4 {
        2 => format!("{clean}=="),
        3 => format!("{clean}="),
        _ => clean,
    };
    BASE64.decode(padded.as_bytes()).ok()
}

pub(super) fn picture_matches_mime(bytes: &[u8], mime: &str) -> bool {
    match mime {
        "image/png" => bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
        "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "image/webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

// ---- Skill side files (`shared/skill-files.ts`) ----------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SkillFileRefusal {
    Name,
    Hidden,
    Generated,
    Deep,
    SecretName,
    Binary,
    Large,
    Secret,
    Duplicate,
    Full,
}

pub(super) fn skill_file_refusal_words(reason: SkillFileRefusal) -> &'static str {
    match reason {
        SkillFileRefusal::Name => "has a name a skill folder can't hold",
        SkillFileRefusal::Hidden => "is hidden",
        SkillFileRefusal::Generated => "is in a generated folder",
        SkillFileRefusal::Deep => "is too deep in folders",
        SkillFileRefusal::SecretName => "is named like a key or password file",
        SkillFileRefusal::Binary => "isn't a text file",
        SkillFileRefusal::Large => "is larger than 128 KB",
        SkillFileRefusal::Secret => "looks like it holds a key or password",
        SkillFileRefusal::Duplicate => "has the same name as another file",
        SkillFileRefusal::Full => "is past the skill's file limit",
    }
}

pub(super) fn skill_file_path_problem(path: &str) -> Option<SkillFileRefusal> {
    static WINDOWS_DEVICE: OnceLock<Regex> = OnceLock::new();
    static SECRET_NAME: OnceLock<Regex> = OnceLock::new();
    let win_dev = WINDOWS_DEVICE.get_or_init(|| {
        Regex::new(r"(?i)^(?:con|prn|aux|nul|com[0-9¹²³]|lpt[0-9¹²³])(?:\..*)?$").expect("win_dev")
    });
    let secret_name = SECRET_NAME.get_or_init(|| {
        Regex::new(r"(?i)^(?:.+\.(?:env|pem|key|p12|pfx|keystore|jks|kdbx|ppk|gpg|asc|crt|cer|der)|env(?:\..*)?|id_(?:rsa|dsa|ecdsa|ed25519)(?:\.pub)?|credentials?(?:\..*)?|secrets?(?:\..*)?|.+[-_.]secrets?\.[a-z]+|tokens?\.(?:json|txt|ya?ml)|auth\.json|service[-_]?account.*\.json|netrc|npmrc|pypirc)$").expect("secret_name")
    });

    if path.is_empty() || utf16_len(path) > 300 {
        return Some(SkillFileRefusal::Name);
    }
    let parts: Vec<&str> = path.split('/').collect();
    for &part in &parts {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.chars().any(|c| {
                c < ' '
                    || c == '\u{007f}'
                    || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\')
            })
            || part.ends_with('.')
            || part.ends_with(' ')
            || win_dev.is_match(part)
            || part.len() > SKILL_FILE_LIMIT_SEGMENT_BYTES
        {
            return Some(SkillFileRefusal::Name);
        }
        if part.starts_with('.') {
            return Some(SkillFileRefusal::Hidden);
        }
        let lower = part.to_lowercase();
        if matches!(lower.as_str(), "node_modules" | "__pycache__" | "venv") {
            return Some(SkillFileRefusal::Generated);
        }
        if lower == "skill.md" {
            return Some(SkillFileRefusal::Name);
        }
    }
    if parts.len() > SKILL_FILE_LIMIT_DEPTH {
        return Some(SkillFileRefusal::Deep);
    }
    if secret_name.is_match(parts.last().copied().unwrap_or("")) {
        return Some(SkillFileRefusal::SecretName);
    }
    None
}

pub(super) fn skill_file_text_bytes(content: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(content).ok()?;
    if text.contains('\0') || text.contains('\u{FFFD}') {
        return None;
    }
    Some(text.to_owned())
}

pub(super) fn skill_file_problem(path: &str, content: &[u8]) -> Option<SkillFileRefusal> {
    if let Some(named) = skill_file_path_problem(path) {
        return Some(named);
    }
    let Some(text) = skill_file_text_bytes(content) else {
        return Some(SkillFileRefusal::Binary);
    };
    if text.len() > SKILL_FILE_LIMIT_FILE_BYTES {
        return Some(SkillFileRefusal::Large);
    }
    if holds_credential(&text) {
        return Some(SkillFileRefusal::Secret);
    }
    None
}

pub(super) type AdmittedSkillFiles = (Vec<(String, String)>, Vec<(String, SkillFileRefusal)>);

pub(super) fn admit_skill_files(files: &[(String, Vec<u8>)]) -> AdmittedSkillFiles {
    let mut ordered: Vec<&(String, Vec<u8>)> = files.iter().collect();
    ordered.sort_by(|a, b| {
        let da = a.0.split('/').count();
        let db = b.0.split('/').count();
        da.cmp(&db).then_with(|| a.0.cmp(&b.0))
    });
    let mut kept: Vec<(String, String)> = Vec::new();
    let mut refused: Vec<(String, SkillFileRefusal)> = Vec::new();
    let mut held = HashSet::new();
    let mut total = 0usize;
    for (path, raw) in ordered {
        if let Some(problem) = skill_file_problem(path, raw) {
            refused.push((path.clone(), problem));
            continue;
        }
        let text = skill_file_text_bytes(raw).expect("validated utf8");
        let size = text.len();
        let key: String = path.nfc().collect::<String>().to_lowercase();
        if held.contains(&key) {
            refused.push((path.clone(), SkillFileRefusal::Duplicate));
        } else if kept.len() >= SKILL_FILE_LIMIT_FILES || total + size > SKILL_FILE_LIMIT_BYTES {
            refused.push((path.clone(), SkillFileRefusal::Full));
        } else {
            held.insert(key);
            kept.push((path.clone(), text));
            total += size;
        }
    }
    (kept, refused)
}

// ---- Package format parsing (`shared/package-format.ts`) ------------------------------------

pub(super) fn is_bot_package(value: &Value) -> bool {
    static FRONTMATTER_V1: OnceLock<Regex> = OnceLock::new();
    match value {
        Value::String(s) => {
            let re = FRONTMATTER_V1.get_or_init(|| {
                Regex::new(r"(?m)^---\r?\n[\s\S]*?\bbotmrr:\s*1\b").expect("v1 fm")
            });
            re.is_match(s)
        }
        Value::Object(map) => map.get("format").and_then(Value::as_str) == Some(PACKAGE_FORMAT),
        _ => false,
    }
}

pub(super) fn package_version_for(pkg: &Obj) -> i64 {
    let count = pkg
        .get("skills")
        .and_then(|s| s.get("entries"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if count > PACKAGE_V2_MAX_SKILLS {
        PACKAGE_VERSION
    } else {
        PACKAGE_V2_VERSION
    }
}

fn is_key_str(s: &str) -> bool {
    !s.is_empty()
        && utf16_len(s) <= 64
        && s.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn is_slug_str(s: &str) -> bool {
    !s.is_empty()
        && utf16_len(s) <= 80
        && s.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_semver_str(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(0|[1-9]\d{0,5})\.(0|[1-9]\d{0,5})\.(0|[1-9]\d{0,5})$").expect("semver")
    })
    .is_match(s)
}

fn is_v1_semver(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    utf16_len(s) <= 30
        && RE
            .get_or_init(|| Regex::new(r"^\d+\.\d+\.\d+$").expect("v1sem"))
            .is_match(s)
}

fn is_org_slug(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9-]{1,30}$").expect("orgslug"))
        .is_match(s)
}

fn is_conn_key(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9_-]{0,27}$").expect("connkey"))
        .is_match(s)
}

fn is_header_name(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[!#$%&'*+.^_`|~0-9A-Za-z-]{1,128}$").expect("hdr"))
        .is_match(s)
}

fn is_app_slug(s: &str) -> bool {
    s != "__proto__"
        && !s.is_empty()
        && utf16_len(s) <= 64
        && s.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub(super) fn is_seed_path(path: &str) -> bool {
    static TOPIC: OnceLock<Regex> = OnceLock::new();
    path == "MEMORY.md"
        || path.strip_prefix("memory/").is_some_and(|rest| {
            TOPIC
                .get_or_init(|| Regex::new(r"^[\w][\w .-]{0,199}\.md$").expect("seed topic"))
                .is_match(rest)
        })
}

fn is_clock_time(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([01]\d|2[0-3]):[0-5]\d$").expect("clock"))
        .is_match(s)
}

fn is_portable_source(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    !RE.get_or_init(|| Regex::new(r"(?i)^(?:[a-z]:[\\/]|[\\/]|\\\\|file:)").expect("portsrc"))
        .is_match(s)
}

fn req_text(val: Option<&Value>, path: &str, max: usize) -> Result<String, PackageFormatError> {
    let Some(Value::String(s)) = val else {
        return Err(PackageFormatError::invalid(format!("{path} must be text")));
    };
    let trimmed = trim(s);
    if trimmed.is_empty() {
        return Err(PackageFormatError::invalid(format!("{path} is required")));
    }
    if utf16_len(trimmed) > max {
        return Err(PackageFormatError::invalid(format!("{path} is too long")));
    }
    Ok(trimmed.to_owned())
}

fn opt_text(
    val: Option<&Value>,
    path: &str,
    max: usize,
) -> Result<Option<String>, PackageFormatError> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = trim(s);
            if trimmed.is_empty() {
                return Ok(None);
            }
            if utf16_len(trimmed) > max {
                return Err(PackageFormatError::invalid(format!("{path} is too long")));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(PackageFormatError::invalid(format!("{path} must be text"))),
    }
}

fn req_one_line(val: Option<&Value>, path: &str, max: usize) -> Result<String, PackageFormatError> {
    let text = req_text(val, path, max)?;
    if !fits_on_one_line(&text) {
        return Err(PackageFormatError::invalid(format!(
            "{path} must fit on one line"
        )));
    }
    Ok(text)
}

fn opt_one_line(
    val: Option<&Value>,
    path: &str,
    max: usize,
) -> Result<Option<String>, PackageFormatError> {
    let text = opt_text(val, path, max)?;
    if let Some(ref s) = text
        && !fits_on_one_line(s)
    {
        return Err(PackageFormatError::invalid(format!(
            "{path} must fit on one line"
        )));
    }
    Ok(text)
}

fn req_int_range(
    val: Option<&Value>,
    path: &str,
    min: i64,
    max: i64,
) -> Result<i64, PackageFormatError> {
    let Some(n) = val.and_then(Value::as_i64) else {
        if let Some(f) = val.and_then(Value::as_f64)
            && f.fract() == 0.0
            && f >= min as f64
            && f <= max as f64
        {
            return Ok(f as i64);
        }
        return Err(PackageFormatError::invalid(format!(
            "{path} must be an integer between {min} and {max}"
        )));
    };
    if n < min || n > max {
        return Err(PackageFormatError::invalid(format!(
            "{path} must be between {min} and {max}"
        )));
    }
    Ok(n)
}

fn validate_cron_schedule(
    expr_raw: &str,
    tz_raw: &str,
    path: &str,
) -> Result<(String, String), PackageFormatError> {
    static TZ_RE: OnceLock<Regex> = OnceLock::new();
    let expr: String = expr_raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if expr.len() > 256 || expr.split(' ').count() != 5 || expr.contains('@') {
        return Err(PackageFormatError::invalid(format!(
            "{path} Cron must have five fields: minute hour day-of-month month weekday (no seconds, year, or macros)"
        )));
    }
    let tz = trim(tz_raw);
    let tz_ok = tz.len() <= 128
        && (tz == "UTC"
            || TZ_RE
                .get_or_init(|| {
                    Regex::new(r"^[A-Za-z][A-Za-z0-9_+-]*(?:/[A-Za-z0-9_+-]+)+$").expect("tz")
                })
                .is_match(tz));
    if !tz_ok {
        return Err(PackageFormatError::invalid(format!(
            "{path} Choose an IANA timezone such as America/New_York, Asia/Kolkata, or UTC"
        )));
    }
    if jiff::tz::TimeZone::get(tz).is_err() {
        return Err(PackageFormatError::invalid(format!(
            "{path} Choose a valid IANA timezone such as America/New_York, Asia/Kolkata, or UTC"
        )));
    }
    // Validate 5 cron fields syntax (minute 0-59, hour 0-23, dom 1-31, month 1-12, dow 0-7).
    let ranges = [(0u32, 59u32), (0, 23), (1, 31), (1, 12), (0, 7)];
    for (field, &(lo, hi)) in expr.split(' ').zip(ranges.iter()) {
        if !valid_cron_field(field, lo, hi) {
            return Err(PackageFormatError::invalid(format!(
                "{path} Invalid cron expression: invalid field {field}"
            )));
        }
    }
    Ok((expr, tz.to_owned()))
}

fn valid_cron_field(field: &str, lo: u32, hi: u32) -> bool {
    if field.is_empty() {
        return false;
    }
    for part in field.split(',') {
        let (base, step) = match part.split_once('/') {
            Some((b, s)) => {
                let Ok(step_num) = s.parse::<u32>() else {
                    return false;
                };
                if step_num == 0 {
                    return false;
                }
                (b, Some(step_num))
            }
            None => (part, None),
        };
        if base == "*" {
            continue;
        }
        if let Some((a, b)) = base.split_once('-') {
            let (Ok(an), Ok(bn)) = (a.parse::<u32>(), b.parse::<u32>()) else {
                return false;
            };
            if an < lo || bn > hi || an > bn {
                return false;
            }
        } else {
            let Ok(n) = base.parse::<u32>() else {
                return false;
            };
            if n < lo || n > hi {
                return false;
            }
            if step.is_some() && n > hi {
                return false;
            }
        }
    }
    true
}

fn parse_routine_schedule(val: Option<&Value>, path: &str) -> Result<Value, PackageFormatError> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return Err(PackageFormatError::invalid(format!("{path} is invalid")));
    };
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "cron" => {
            if obj
                .keys()
                .any(|k| !matches!(k.as_str(), "type" | "expression" | "timeZone"))
            {
                return Err(PackageFormatError::invalid(format!(
                    "{path} Cron schedules accept only type, expression and timeZone"
                )));
            }
            let expr = req_text(obj.get("expression"), &format!("{path}.expression"), 256)?;
            let tz = req_text(obj.get("timeZone"), &format!("{path}.timeZone"), 100)?;
            let (expr_norm, tz_norm) = validate_cron_schedule(&expr, &tz, path)?;
            Ok(json!({ "type": "cron", "expression": expr_norm, "timeZone": tz_norm }))
        }
        "once" => {
            let at = req_int_range(
                obj.get("at"),
                &format!("{path}.at"),
                i64::MIN / 2,
                i64::MAX / 2,
            )?;
            Ok(json!({ "type": "once", "at": at }))
        }
        "daily" => {
            let time = req_text(obj.get("time"), &format!("{path}.time"), 5)?;
            if !is_clock_time(&time) {
                return Err(PackageFormatError::invalid(format!(
                    "{path}.time must use HH:MM"
                )));
            }
            let Some(days_arr) = obj.get("weekdays").and_then(Value::as_array) else {
                return Err(PackageFormatError::invalid(format!(
                    "{path}.weekdays is invalid"
                )));
            };
            if days_arr.is_empty() || days_arr.len() > 7 {
                return Err(PackageFormatError::invalid(format!(
                    "{path}.weekdays is invalid"
                )));
            }
            let mut weekdays = Vec::with_capacity(days_arr.len());
            for (i, d) in days_arr.iter().enumerate() {
                weekdays.push(req_int_range(
                    Some(d),
                    &format!("{path}.weekdays[{i}]"),
                    0,
                    6,
                )?);
            }
            Ok(json!({ "type": "daily", "time": time, "weekdays": weekdays }))
        }
        "interval" => {
            let every = req_int_range(
                obj.get("everyMinutes"),
                &format!("{path}.everyMinutes"),
                5,
                1440,
            )?;
            let anchor = req_int_range(
                obj.get("anchorAt"),
                &format!("{path}.anchorAt"),
                0,
                MAX_DATE_MS,
            )?;
            let mut out = Map::new();
            out.insert("type".into(), json!("interval"));
            out.insert("everyMinutes".into(), json!(every));
            out.insert("anchorAt".into(), json!(anchor));
            if let Some(wd_val) = obj.get("weekdays") {
                let Some(arr) = wd_val.as_array() else {
                    return Err(PackageFormatError::invalid(format!(
                        "{path}.weekdays is invalid"
                    )));
                };
                if arr.is_empty() || arr.len() > 7 {
                    return Err(PackageFormatError::invalid(format!(
                        "{path}.weekdays is invalid"
                    )));
                }
                let mut seen = HashSet::new();
                let mut days = Vec::with_capacity(arr.len());
                for (i, d) in arr.iter().enumerate() {
                    let n = req_int_range(Some(d), &format!("{path}.weekdays[{i}]"), 0, 6)?;
                    if !seen.insert(n) {
                        return Err(PackageFormatError::invalid(format!(
                            "{path}.weekdays must contain unique weekdays"
                        )));
                    }
                    days.push(n);
                }
                out.insert("weekdays".into(), json!(days));
            }
            if let Some(win_val) = obj.get("window") {
                let Some(win) = win_val.as_object() else {
                    return Err(PackageFormatError::invalid(format!(
                        "{path}.window is invalid"
                    )));
                };
                if win.keys().any(|k| !matches!(k.as_str(), "start" | "end")) {
                    return Err(PackageFormatError::invalid(format!(
                        "{path}.window has unknown fields"
                    )));
                }
                let start = win.get("start").and_then(Value::as_str).unwrap_or("");
                let end = win.get("end").and_then(Value::as_str).unwrap_or("");
                if !is_clock_time(start) {
                    return Err(PackageFormatError::invalid(format!(
                        "{path}.window.start must use HH:MM"
                    )));
                }
                if !is_clock_time(end) {
                    return Err(PackageFormatError::invalid(format!(
                        "{path}.window.end must use HH:MM"
                    )));
                }
                if start >= end {
                    return Err(PackageFormatError::invalid(format!(
                        "{path}.window must end later on the same day"
                    )));
                }
                let sm: i64 = start[0..2].parse::<i64>().unwrap_or(0) * 60
                    + start[3..5].parse::<i64>().unwrap_or(0);
                let em: i64 = end[0..2].parse::<i64>().unwrap_or(0) * 60
                    + end[3..5].parse::<i64>().unwrap_or(0);
                if em - sm < every {
                    return Err(PackageFormatError::invalid(format!(
                        "{path}.window must be at least as long as the interval cadence"
                    )));
                }
                out.insert("window".into(), json!({ "start": start, "end": end }));
            }
            if let Some(ends_val) = obj.get("endsAt") {
                let ends =
                    req_int_range(Some(ends_val), &format!("{path}.endsAt"), 0, MAX_DATE_MS)?;
                if ends < anchor {
                    return Err(PackageFormatError::invalid(format!(
                        "{path}.endsAt must not be before the interval anchor"
                    )));
                }
                out.insert("endsAt".into(), json!(ends));
            }
            Ok(Value::Object(out))
        }
        _ => Err(PackageFormatError::invalid(format!("{path} is invalid"))),
    }
}

fn parse_requirements(val: Option<&Value>, path: &str) -> Result<Value, PackageFormatError> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return Err(PackageFormatError::invalid(format!("{path} is required")));
    };
    let Some(apps_arr) = obj.get("apps").and_then(Value::as_array) else {
        return Err(PackageFormatError::invalid(format!(
            "{path}.apps is required"
        )));
    };
    if apps_arr.len() > 30 {
        return Err(PackageFormatError::invalid(format!(
            "{path}.apps has too many items"
        )));
    }
    let mut apps = Vec::with_capacity(apps_arr.len());
    for (i, item) in apps_arr.iter().enumerate() {
        let ap = format!("{path}.apps[{i}]");
        let Some(aobj) = item.as_object() else {
            return Err(PackageFormatError::invalid(format!("{ap} is invalid")));
        };
        let slug = req_text(aobj.get("slug"), &format!("{ap}.slug"), 64)?;
        if !is_app_slug(&slug) {
            return Err(PackageFormatError::invalid(format!(
                "{ap}.slug may only contain lowercase letters, numbers, - and _"
            )));
        }
        let label = req_text(aobj.get("label"), &format!("{ap}.label"), 100)?;
        let reason = req_text(aobj.get("reason"), &format!("{ap}.reason"), 240)?;
        let mut out = Map::new();
        out.insert("slug".into(), json!(slug));
        out.insert("label".into(), json!(label));
        out.insert("reason".into(), json!(reason));
        if let Some(opt_val) = aobj.get("optional") {
            let Some(b) = opt_val.as_bool() else {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.optional must be boolean"
                )));
            };
            out.insert("optional".into(), Value::Bool(b));
        }
        apps.push(Value::Object(out));
    }
    let Some(caps_arr) = obj.get("capabilities").and_then(Value::as_array) else {
        return Err(PackageFormatError::invalid(format!(
            "{path}.capabilities is required"
        )));
    };
    if caps_arr.len() > 20 {
        return Err(PackageFormatError::invalid(format!(
            "{path}.capabilities has too many items"
        )));
    }
    let mut capabilities = Vec::with_capacity(caps_arr.len());
    for (i, c) in caps_arr.iter().enumerate() {
        capabilities.push(Value::String(req_text(
            Some(c),
            &format!("{path}.capabilities[{i}]"),
            80,
        )?));
    }
    let mut out = Map::new();
    out.insert("apps".into(), Value::Array(apps));
    out.insert("capabilities".into(), Value::Array(capabilities));
    if let Some(plat_val) = obj.get("platforms") {
        let Some(plat_arr) = plat_val.as_array() else {
            return Err(PackageFormatError::invalid(format!(
                "{path}.platforms is invalid"
            )));
        };
        if plat_arr.len() > 10 {
            return Err(PackageFormatError::invalid(format!(
                "{path}.platforms has too many items"
            )));
        }
        let mut platforms = Vec::with_capacity(plat_arr.len());
        for (i, p) in plat_arr.iter().enumerate() {
            platforms.push(Value::String(req_text(
                Some(p),
                &format!("{path}.platforms[{i}]"),
                80,
            )?));
        }
        out.insert("platforms".into(), Value::Array(platforms));
    }
    Ok(Value::Object(out))
}

fn parse_appearance(
    val: Option<&Value>,
    path: &str,
    allow_avatar: bool,
) -> Result<Value, PackageFormatError> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return Err(PackageFormatError::invalid(format!("{path} is required")));
    };
    let color = obj.get("color").and_then(Value::as_str).unwrap_or("");
    if !MAUS_COLOR_NAMES.contains(&color) {
        return Err(PackageFormatError::invalid(format!(
            "{path}.color is not supported"
        )));
    }
    let mut out = Map::new();
    out.insert("color".into(), json!(color));
    if let Some(expr) = opt_text(
        obj.get("mascotExpression"),
        &format!("{path}.mascotExpression"),
        80,
    )? {
        out.insert("mascotExpression".into(), json!(expr));
    }
    if let Some(body) = opt_text(obj.get("mascotBody"), &format!("{path}.mascotBody"), 40)? {
        out.insert("mascotBody".into(), json!(body));
    }
    if allow_avatar && let Some(av_val) = obj.get("avatar") {
        let ap = format!("{path}.avatar");
        let Some(av) = av_val.as_object() else {
            return Err(PackageFormatError::invalid(format!("{ap} is invalid")));
        };
        let mime = av.get("mime").and_then(Value::as_str).unwrap_or("");
        if !matches!(mime, "image/png" | "image/jpeg" | "image/webp") {
            return Err(PackageFormatError::invalid(format!(
                "{ap}.mime must be a PNG, JPEG or WebP picture"
            )));
        }
        let Some(data) = av.get("data").and_then(Value::as_str) else {
            return Err(PackageFormatError::invalid(format!(
                "{ap}.data must be text"
            )));
        };
        if data.len() > 87_384 {
            return Err(PackageFormatError::invalid(format!(
                "{ap}.data is larger than 64 KB"
            )));
        }
        static B64_RE: OnceLock<Regex> = OnceLock::new();
        if !B64_RE
            .get_or_init(|| Regex::new(r"^[A-Za-z0-9+/]+={0,2}$").expect("b64"))
            .is_match(data)
        {
            return Err(PackageFormatError::invalid(format!(
                "{ap}.data must be base64"
            )));
        }
        let Some(bytes) = decode_base64_js(data) else {
            return Err(PackageFormatError::invalid(format!(
                "{ap}.data must be base64"
            )));
        };
        if bytes.len() > AVATAR_MAX_BYTES {
            return Err(PackageFormatError::invalid(format!(
                "{ap}.data is larger than 64 KB"
            )));
        }
        if !picture_matches_mime(&bytes, mime) {
            return Err(PackageFormatError::invalid(format!(
                "{ap}.data is not a {} picture",
                mime[6..].to_uppercase()
            )));
        }
        let crop = av.get("crop").and_then(Value::as_str).unwrap_or("");
        if !matches!(crop, "circle" | "rounded" | "square") {
            return Err(PackageFormatError::invalid(format!(
                "{ap}.crop must be circle, rounded or square"
            )));
        }
        out.insert(
            "avatar".into(),
            json!({ "mime": mime, "data": data, "crop": crop }),
        );
    }
    Ok(Value::Object(out))
}

fn parse_seed(val: Option<&Value>, path: &str) -> Result<Option<Value>, PackageFormatError> {
    let Some(sv) = val else {
        return Ok(None);
    };
    let Some(obj) = sv.as_object() else {
        return Err(PackageFormatError::invalid(format!("{path} is invalid")));
    };
    let Some(mem) = obj.get("memory").and_then(Value::as_object) else {
        return Err(PackageFormatError::invalid(format!(
            "{path}.memory is required"
        )));
    };
    if mem.len() > SEED_MAX_FILES {
        return Err(PackageFormatError::invalid(format!(
            "{path}.memory has more than {SEED_MAX_FILES} files"
        )));
    }
    let mut total = 0usize;
    let mut out = Map::new();
    for (p, tv) in mem {
        if !is_seed_path(p) {
            let quoted = serde_json::to_string(p).unwrap_or_else(|_| format!("\"{p}\""));
            return Err(PackageFormatError::invalid(format!(
                "{path}.memory[{quoted}] must be MEMORY.md or memory/<topic>.md; daily logs never travel"
            )));
        }
        let Some(text) = tv.as_str() else {
            let quoted = serde_json::to_string(p).unwrap_or_else(|_| format!("\"{p}\""));
            return Err(PackageFormatError::invalid(format!(
                "{path}.memory[{quoted}] must be text"
            )));
        };
        if text.len() > SEED_FILE_MAX_BYTES {
            let quoted = serde_json::to_string(p).unwrap_or_else(|_| format!("\"{p}\""));
            return Err(PackageFormatError::invalid(format!(
                "{path}.memory[{quoted}] is larger than 256 KB"
            )));
        }
        total += text.len();
        out.insert(p.clone(), Value::String(text.to_owned()));
    }
    if total > SEED_MAX_BYTES {
        return Err(PackageFormatError::invalid(format!(
            "{path}.memory is larger than 1 MB in total"
        )));
    }
    Ok(Some(json!({ "memory": Value::Object(out) })))
}

fn parse_portable_skill(val: &Value, idx: usize) -> Result<Value, PackageFormatError> {
    let Some(obj) = val.as_object() else {
        return Err(PackageFormatError::invalid(format!(
            "skills[{idx}] is invalid"
        )));
    };
    let label = obj
        .get("name")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| idx.to_string());
    let sp = format!("skills[{label}]");
    let name = req_text(obj.get("name"), &format!("{sp}.name"), 64)?;
    if !is_skill_name(&name) {
        return Err(PackageFormatError::invalid(format!(
            "{sp}.name must be a lowercase skill name"
        )));
    }
    let description = req_text(obj.get("description"), &format!("{sp}.description"), 1024)?;
    let source = opt_text(obj.get("source"), &format!("{sp}.source"), 2000)?;
    if let Some(ref src) = source
        && !is_portable_source(src)
    {
        return Err(PackageFormatError::invalid(format!(
            "{sp}.source must not be an absolute path"
        )));
    }
    let license = opt_text(obj.get("license"), &format!("{sp}.license"), 200)?;
    let compatibility = opt_text(
        obj.get("compatibility"),
        &format!("{sp}.compatibility"),
        200,
    )?;
    let Some(instructions) = obj.get("instructions").and_then(Value::as_str) else {
        return Err(PackageFormatError::invalid(format!(
            "{sp}.instructions must be text"
        )));
    };
    if instructions.is_empty() {
        return Err(PackageFormatError::invalid(format!(
            "{sp}.instructions is required"
        )));
    }
    if utf16_len(instructions) > SKILL_FILE_MAX_BYTES {
        return Err(PackageFormatError::invalid(format!(
            "{sp}.instructions is too long"
        )));
    }
    if instructions.len() > SKILL_FILE_MAX_BYTES {
        return Err(PackageFormatError::invalid(format!(
            "{sp}.instructions is too large"
        )));
    }
    if !(instructions.starts_with("---\n") || instructions.starts_with("---\r\n")) {
        return Err(PackageFormatError::invalid(format!(
            "{sp}.instructions must start with SKILL.md frontmatter"
        )));
    }
    let mut out = Map::new();
    out.insert("name".into(), json!(name));
    out.insert("description".into(), json!(description));
    if let Some(s) = source {
        out.insert("source".into(), json!(s));
    }
    if let Some(l) = license {
        out.insert("license".into(), json!(l));
    }
    if let Some(c) = compatibility {
        out.insert("compatibility".into(), json!(c));
    }
    out.insert("instructions".into(), json!(instructions));

    if let Some(files_val) = obj.get("files") {
        let Some(arr) = files_val.as_array() else {
            return Err(PackageFormatError::invalid(format!(
                "{sp}.files is invalid"
            )));
        };
        if arr.len() > SKILL_FILE_LIMIT_FILES {
            return Err(PackageFormatError::invalid(format!(
                "{sp}.files must have at most {SKILL_FILE_LIMIT_FILES} files"
            )));
        }
        let mut raw_files = Vec::with_capacity(arr.len());
        let mut out_files = Vec::with_capacity(arr.len());
        for (fi, fv) in arr.iter().enumerate() {
            let Some(fobj) = fv.as_object() else {
                return Err(PackageFormatError::invalid(format!(
                    "{sp}.files[{fi}] is invalid"
                )));
            };
            let Some(fpath) = fobj.get("path").and_then(Value::as_str) else {
                return Err(PackageFormatError::invalid(format!(
                    "{sp}.files[{fi}].path must be text"
                )));
            };
            let Some(fcontent) = fobj.get("content").and_then(Value::as_str) else {
                return Err(PackageFormatError::invalid(format!(
                    "{sp}.files[{fi}].content must be text"
                )));
            };
            raw_files.push((fpath.to_owned(), fcontent.as_bytes().to_vec()));
            out_files.push(json!({ "path": fpath, "content": fcontent }));
        }
        let (_kept, refused) = admit_skill_files(&raw_files);
        if let Some((bad_path, reason)) = refused.first() {
            return Err(PackageFormatError::invalid(format!(
                "{sp}.files {} {}",
                slice_utf16(bad_path, 0, 120),
                skill_file_refusal_words(*reason)
            )));
        }
        out.insert("files".into(), Value::Array(out_files));
    }
    Ok(Value::Object(out))
}

fn check_skill_entries(entries: &[Value]) -> Result<(), PackageFormatError> {
    for entry in entries {
        let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
        let description = entry
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let instructions = entry
            .get("instructions")
            .and_then(Value::as_str)
            .unwrap_or("");
        let parsed = parse_skill_md(instructions)
            .map_err(|e| PackageFormatError::invalid(format!("Skill {name} is invalid: {e}")))?;
        if parsed.name != name {
            return Err(PackageFormatError::invalid(format!(
                "Skill {name} does not match its SKILL.md name"
            )));
        }
        if parsed.description != description {
            return Err(PackageFormatError::invalid(format!(
                "Skill {name} does not match its description"
            )));
        }
        if let Some(lic) = entry.get("license").and_then(Value::as_str)
            && parsed.license.as_deref() != Some(lic)
        {
            return Err(PackageFormatError::invalid(format!(
                "Skill {name} does not match its license"
            )));
        }
        if let Some(compat) = entry.get("compatibility").and_then(Value::as_str)
            && parsed.compatibility.as_deref() != Some(compat)
        {
            return Err(PackageFormatError::invalid(format!(
                "Skill {name} does not match its compatibility"
            )));
        }
    }
    Ok(())
}

fn parse_room(val: &Value, idx: usize) -> Result<Value, PackageFormatError> {
    let Some(obj) = val.as_object() else {
        return Err(PackageFormatError::invalid(format!(
            "rooms[{idx}] is invalid"
        )));
    };
    let label = obj
        .get("key")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| idx.to_string());
    let rp = format!("rooms[{label}]");
    let key = req_text(obj.get("key"), &format!("{rp}.key"), 64)?;
    if !is_key_str(&key) {
        return Err(PackageFormatError::invalid(format!(
            "{rp}.key may only contain lowercase letters, numbers, - and _"
        )));
    }
    let name = req_text(obj.get("name"), &format!("{rp}.name"), 100)?;
    let Some(mem_arr) = obj.get("members").and_then(Value::as_array) else {
        return Err(PackageFormatError::invalid(format!(
            "{rp}.members is required"
        )));
    };
    if mem_arr.is_empty() || mem_arr.len() > 200 {
        return Err(PackageFormatError::invalid(format!(
            "{rp}.members is invalid"
        )));
    }
    let mut members = Vec::with_capacity(mem_arr.len());
    for (mi, mv) in mem_arr.iter().enumerate() {
        let mk = req_text(Some(mv), &format!("{rp}.members[{mi}]"), 64)?;
        if !is_key_str(&mk) {
            return Err(PackageFormatError::invalid(format!(
                "{rp}.members[{mi}] may only contain lowercase letters, numbers, - and _"
            )));
        }
        members.push(mk);
    }
    let bulletin = opt_text(obj.get("bulletin"), &format!("{rp}.bulletin"), 12_000)?;
    let Some(resp_obj) = obj.get("defaultResponder").and_then(Value::as_object) else {
        return Err(PackageFormatError::invalid(format!(
            "{rp}.defaultResponder is required"
        )));
    };
    let rkind = resp_obj.get("kind").and_then(Value::as_str).unwrap_or("");
    let default_responder = match rkind {
        "agent" => {
            let ak = req_text(
                resp_obj.get("agent"),
                &format!("{rp}.defaultResponder.agent"),
                64,
            )?;
            if !is_key_str(&ak) {
                return Err(PackageFormatError::invalid(format!(
                    "{rp}.defaultResponder.agent may only contain lowercase letters, numbers, - and _"
                )));
            }
            json!({ "kind": "agent", "agent": ak })
        }
        "everyone" => json!({ "kind": "everyone" }),
        "mentions" => json!({ "kind": "mentions" }),
        "auto" => {
            let mut r = Map::new();
            r.insert("kind".into(), json!("auto"));
            if let Some(av) = resp_obj.get("agent") {
                let ak = req_text(Some(av), &format!("{rp}.defaultResponder.agent"), 64)?;
                if !is_key_str(&ak) {
                    return Err(PackageFormatError::invalid(format!(
                        "{rp}.defaultResponder.agent may only contain lowercase letters, numbers, - and _"
                    )));
                }
                r.insert("agent".into(), json!(ak));
            }
            Value::Object(r)
        }
        // Unknown future responder kind degrades to first member as lead (`knownRoomResponder`).
        _ if resp_obj.get("kind").is_some_and(Value::is_string) => {
            if let Some(first) = members.first() {
                json!({ "kind": "agent", "agent": first })
            } else {
                json!({ "kind": "mentions" })
            }
        }
        _ => {
            return Err(PackageFormatError::invalid(format!(
                "{rp}.defaultResponder is invalid"
            )));
        }
    };
    let mut out = Map::new();
    out.insert("key".into(), json!(key));
    out.insert("name".into(), json!(name));
    out.insert("members".into(), json!(members));
    if let Some(b) = bulletin {
        out.insert("bulletin".into(), json!(b));
    }
    out.insert("defaultResponder".into(), default_responder);
    Ok(Value::Object(out))
}

fn parse_playbooks(val: Option<&Value>) -> Result<Option<Vec<Value>>, PackageFormatError> {
    let Some(pv) = val else {
        return Ok(None);
    };
    let Some(arr) = pv.as_array() else {
        return Err(PackageFormatError::invalid("playbooks is invalid"));
    };
    if arr.len() > 80 {
        return Err(PackageFormatError::invalid("playbooks has too many items"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(PackageFormatError::invalid(format!(
                "playbooks[{i}] is invalid"
            )));
        };
        let label = obj
            .get("key")
            .and_then(Value::as_str)
            .map(trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| i.to_string());
        let pp = format!("playbooks[{label}]");
        let key = req_text(obj.get("key"), &format!("{pp}.key"), 64)?;
        if !is_key_str(&key) {
            return Err(PackageFormatError::invalid(format!(
                "{pp}.key may only contain lowercase letters, numbers, - and _"
            )));
        }
        let name = req_text(obj.get("name"), &format!("{pp}.name"), 100)?;
        let summary = req_text(obj.get("summary"), &format!("{pp}.summary"), 300)?;
        let Some(trig_arr) = obj.get("triggers").and_then(Value::as_array) else {
            return Err(PackageFormatError::invalid(format!(
                "{pp}.triggers is required"
            )));
        };
        if trig_arr.is_empty() || trig_arr.len() > 30 {
            return Err(PackageFormatError::invalid(format!(
                "{pp}.triggers is invalid"
            )));
        }
        let mut triggers = Vec::with_capacity(trig_arr.len());
        for (ti, tv) in trig_arr.iter().enumerate() {
            triggers.push(Value::String(req_text(
                Some(tv),
                &format!("{pp}.triggers[{ti}]"),
                100,
            )?));
        }
        let instructions = req_text(
            obj.get("instructions"),
            &format!("{pp}.instructions"),
            24_000,
        )?;
        out.push(json!({
            "key": key,
            "name": name,
            "summary": summary,
            "triggers": triggers,
            "instructions": instructions,
        }));
    }
    Ok(Some(out))
}

fn parse_examples(val: Option<&Value>) -> Result<Option<Vec<Value>>, PackageFormatError> {
    let Some(ev) = val else {
        return Ok(None);
    };
    let Some(arr) = ev.as_array() else {
        return Err(PackageFormatError::invalid("package.examples is invalid"));
    };
    if arr.len() > 12 {
        return Err(PackageFormatError::invalid(
            "package.examples has too many items",
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let ep = format!("package.examples[{i}]");
        let Some(obj) = item.as_object() else {
            return Err(PackageFormatError::invalid(format!("{ep} is invalid")));
        };
        let title = req_text(obj.get("title"), &format!("{ep}.title"), 120)?;
        let input = req_text(obj.get("input"), &format!("{ep}.input"), 4_000)?;
        let output = req_text(obj.get("output"), &format!("{ep}.output"), 8_000)?;
        out.push(json!({ "title": title, "input": input, "output": output }));
    }
    Ok(Some(out))
}

fn unique_keys<'a>(
    values: impl Iterator<Item = &'a str>,
    label: &str,
) -> Result<HashSet<&'a str>, PackageFormatError> {
    let mut seen = HashSet::new();
    for v in values {
        if !seen.insert(v) {
            return Err(PackageFormatError::invalid(format!(
                "Duplicate {label} key: {v}"
            )));
        }
    }
    Ok(seen)
}

fn is_loopback_host(host: &str) -> bool {
    static IP127: OnceLock<Regex> = OnceLock::new();
    host == "localhost"
        || host == "[::1]"
        || IP127
            .get_or_init(|| Regex::new(r"^127(?:\.\d{1,3}){3}$").expect("127"))
            .is_match(host)
}

fn parse_markdown_v1(markdown: &str) -> Result<Value, PackageFormatError> {
    if utf16_len(markdown) > PACKAGE_MAX_BYTES {
        return Err(PackageFormatError::new(
            PackageErrorCode::TooLarge,
            "This package is larger than 4 MB.",
        ));
    }
    if markdown.len() > BOTMRR_MARKDOWN_MAX_BYTES {
        return Err(PackageFormatError::new(
            PackageErrorCode::TooLarge,
            "The bot playbook is too large",
        ));
    }
    static FM: OnceLock<Regex> = OnceLock::new();
    let re = FM.get_or_init(|| Regex::new(r"(?s)^---\r?\n(.*?)\r?\n---(?:\r?\n|$)").expect("fm"));
    let Some(caps) = re.captures(markdown) else {
        return Err(PackageFormatError::new(
            PackageErrorCode::NotAPackage,
            "This Markdown is missing YAML frontmatter",
        ));
    };
    let metadata = parse_yaml(&caps[1]).map_err(|_| {
        PackageFormatError::new(
            PackageErrorCode::NotAPackage,
            "This Markdown has invalid YAML frontmatter",
        )
    })?;
    let Value::Object(mut map) = metadata else {
        return Err(PackageFormatError::new(
            PackageErrorCode::NotAPackage,
            "This Markdown is missing its BotMRR blueprint",
        ));
    };
    let botmrr = map.remove("botmrr");
    if botmrr.as_ref().and_then(Value::as_i64) != Some(BOTMRR_MARKDOWN_VERSION) {
        return Err(PackageFormatError::new(
            PackageErrorCode::UnsupportedVersion,
            "BotMRR Markdown version is not supported",
        ));
    }
    for heading in [
        "Activation",
        "Mission",
        "Outcomes",
        "Connections",
        "Team",
        "Chief of Staff",
        "Completion rule",
    ] {
        if !markdown.contains(&format!("## {heading}")) {
            return Err(PackageFormatError::invalid(format!(
                "This Markdown is missing its {heading} section"
            )));
        }
    }
    Ok(json!({
        "format": PACKAGE_FORMAT,
        "version": PACKAGE_V1_VERSION,
        "package": Value::Object(map),
    }))
}

fn normalize_v1_release(release: &str) -> String {
    release
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0).to_string())
        .collect::<Vec<_>>()
        .join(".")
}

fn parse_and_upgrade_v1(source: &Value) -> Result<Value, PackageFormatError> {
    let Some(root) = source.as_object() else {
        return Err(PackageFormatError::new(
            PackageErrorCode::NotAPackage,
            "This is not an OpenMaus package",
        ));
    };
    if root.get("format").and_then(Value::as_str) != Some(PACKAGE_FORMAT) {
        return Err(PackageFormatError::invalid(
            "This is not an OpenMaus package",
        ));
    }
    if root.get("version").and_then(Value::as_i64) != Some(PACKAGE_V1_VERSION) {
        return Err(PackageFormatError::invalid(
            "Package version is not supported",
        ));
    }
    let Some(pkg) = root.get("package").and_then(Value::as_object) else {
        return Err(PackageFormatError::invalid("package is required"));
    };
    let id = req_text(pkg.get("id"), "package.id", 80)?;
    if !is_slug_str(&id) {
        return Err(PackageFormatError::invalid(
            "package.id must be a lowercase slug",
        ));
    }
    let release = req_text(pkg.get("release"), "package.release", 30)?;
    if !is_v1_semver(&release) {
        return Err(PackageFormatError::invalid(
            "package.release must be semantic versioning",
        ));
    }
    let name = req_text(pkg.get("name"), "package.name", 100)?;
    let tagline = req_text(pkg.get("tagline"), "package.tagline", 160)?;
    let summary = req_text(pkg.get("summary"), "package.summary", 2_000)?;
    let category = req_text(pkg.get("category"), "package.category", 80)?;
    let Some(author_obj) = pkg.get("author").and_then(Value::as_object) else {
        return Err(PackageFormatError::invalid("package.author is required"));
    };
    let author_name = req_text(author_obj.get("name"), "package.author.name", 100)?;
    let author_url = opt_text(author_obj.get("url"), "package.author.url", 500)?;
    let license = req_text(pkg.get("license"), "package.license", 80)?;
    let Some(outcomes_arr) = pkg.get("outcomes").and_then(Value::as_array) else {
        return Err(PackageFormatError::invalid("package.outcomes is required"));
    };
    if outcomes_arr.is_empty() || outcomes_arr.len() > 12 {
        return Err(PackageFormatError::invalid("package.outcomes is invalid"));
    }
    let mut outcomes = Vec::with_capacity(outcomes_arr.len());
    for (i, ov) in outcomes_arr.iter().enumerate() {
        outcomes.push(Value::String(req_text(
            Some(ov),
            &format!("package.outcomes.{i}"),
            240,
        )?));
    }
    let setup_minutes = req_int_range(pkg.get("setupMinutes"), "package.setupMinutes", 1, 240)?;
    let requirements = parse_requirements(pkg.get("requirements"), "package.requirements")?;

    let Some(agents_arr) = pkg.get("agents").and_then(Value::as_array) else {
        return Err(PackageFormatError::invalid("package.agents is required"));
    };
    if agents_arr.is_empty() || agents_arr.len() > 200 {
        return Err(PackageFormatError::invalid("package.agents is invalid"));
    }
    let mut agents = Vec::with_capacity(agents_arr.len());
    for (i, av) in agents_arr.iter().enumerate() {
        let ap = format!("package.agents.{i}");
        let Some(aobj) = av.as_object() else {
            return Err(PackageFormatError::invalid(format!("{ap} is invalid")));
        };
        let key = req_text(aobj.get("key"), &format!("{ap}.key"), 64)?;
        if !is_key_str(&key) {
            return Err(PackageFormatError::invalid(format!(
                "{ap}.key may only contain lowercase letters, numbers, - and _"
            )));
        }
        let aname = req_text(aobj.get("name"), &format!("{ap}.name"), 100)?;
        let title = opt_text(aobj.get("title"), &format!("{ap}.title"), 200)?;
        let description = opt_text(aobj.get("description"), &format!("{ap}.description"), 4_000)?;
        let soul = match aobj.get("soul") {
            None => None,
            Some(Value::String(s)) => {
                if s.len() > SOUL_MAX_BYTES {
                    return Err(PackageFormatError::invalid(format!(
                        "{ap}.soul standing instructions must be at most {SOUL_MAX_BYTES} bytes"
                    )));
                }
                Some(s.clone())
            }
            Some(_) => {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.soul must be text"
                )));
            }
        };
        let appearance =
            parse_appearance(aobj.get("appearance"), &format!("{ap}.appearance"), false)?;
        let mut aout = Map::new();
        aout.insert("key".into(), json!(key));
        aout.insert("name".into(), json!(aname));
        if let Some(t) = title {
            aout.insert("title".into(), json!(t));
        }
        if let Some(d) = description {
            aout.insert("description".into(), json!(d));
        }
        if let Some(s) = soul {
            aout.insert("soul".into(), json!(s));
        }
        aout.insert("appearance".into(), appearance);
        if let Some(pbv) = aobj.get("playbooks") {
            let Some(pba) = pbv.as_array() else {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.playbooks is invalid"
                )));
            };
            if pba.len() > 40 {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.playbooks has too many items"
                )));
            }
            let mut pbs = Vec::with_capacity(pba.len());
            for (pi, item) in pba.iter().enumerate() {
                let k = req_text(Some(item), &format!("{ap}.playbooks.{pi}"), 64)?;
                if !is_key_str(&k) {
                    return Err(PackageFormatError::invalid(format!(
                        "{ap}.playbooks.{pi} may only contain lowercase letters, numbers, - and _"
                    )));
                }
                pbs.push(Value::String(k));
            }
            aout.insert("playbooks".into(), Value::Array(pbs));
        }
        if let Some(skv) = aobj.get("skills") {
            let Some(ska) = skv.as_array() else {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.skills is invalid"
                )));
            };
            if ska.len() > PACKAGE_V1_MAX_SKILLS {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.skills has too many items"
                )));
            }
            let mut sks = Vec::with_capacity(ska.len());
            for (si, item) in ska.iter().enumerate() {
                let s = req_text(Some(item), &format!("{ap}.skills.{si}"), 64)?;
                if !is_skill_name(&s) {
                    return Err(PackageFormatError::invalid(format!(
                        "{ap}.skills.{si} must be a lowercase skill name"
                    )));
                }
                sks.push(Value::String(s));
            }
            aout.insert("skills".into(), Value::Array(sks));
        }
        agents.push(Value::Object(aout));
    }

    let chief = match pkg.get("chiefOfStaff") {
        None => None,
        Some(v) => {
            let k = req_text(Some(v), "package.chiefOfStaff", 64)?;
            if !is_key_str(&k) {
                return Err(PackageFormatError::invalid(
                    "package.chiefOfStaff may only contain lowercase letters, numbers, - and _",
                ));
            }
            Some(k)
        }
    };

    let rooms = match pkg.get("rooms") {
        None => None,
        Some(rv) => {
            let Some(arr) = rv.as_array() else {
                return Err(PackageFormatError::invalid("package.rooms is invalid"));
            };
            if arr.len() > 30 {
                return Err(PackageFormatError::invalid(
                    "package.rooms has too many items",
                ));
            }
            let mut list = Vec::with_capacity(arr.len());
            for (i, r) in arr.iter().enumerate() {
                list.push(parse_room(r, i)?);
            }
            Some(list)
        }
    };

    let routines = match pkg.get("routines") {
        None => None,
        Some(rv) => {
            let Some(arr) = rv.as_array() else {
                return Err(PackageFormatError::invalid("package.routines is invalid"));
            };
            if arr.len() > 50 {
                return Err(PackageFormatError::invalid(
                    "package.routines has too many items",
                ));
            }
            let mut list = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                let rp = format!("package.routines.{i}");
                let Some(robj) = item.as_object() else {
                    return Err(PackageFormatError::invalid(format!("{rp} is invalid")));
                };
                let key = req_text(robj.get("key"), &format!("{rp}.key"), 64)?;
                if !is_key_str(&key) {
                    return Err(PackageFormatError::invalid(format!(
                        "{rp}.key may only contain lowercase letters, numbers, - and _"
                    )));
                }
                let rname = req_text(robj.get("name"), &format!("{rp}.name"), 80)?;
                let agent = req_text(robj.get("agent"), &format!("{rp}.agent"), 64)?;
                if !is_key_str(&agent) {
                    return Err(PackageFormatError::invalid(format!(
                        "{rp}.agent may only contain lowercase letters, numbers, - and _"
                    )));
                }
                let prompt = req_text(robj.get("prompt"), &format!("{rp}.prompt"), 20_000)?;
                let run_on = robj.get("runOn").and_then(Value::as_str).unwrap_or("");
                if !matches!(run_on, "maus" | "cloud") {
                    return Err(PackageFormatError::invalid(format!(
                        "{rp}.runOn is invalid"
                    )));
                }
                let schedule =
                    parse_routine_schedule(robj.get("schedule"), &format!("{rp}.schedule"))?;
                let duration = req_int_range(
                    robj.get("durationMinutes"),
                    &format!("{rp}.durationMinutes"),
                    5,
                    240,
                )?;
                if robj.get("enabledAfterInstall").and_then(Value::as_bool) != Some(false) {
                    return Err(PackageFormatError::invalid(format!(
                        "{rp}.enabledAfterInstall must be false"
                    )));
                }
                let mut rout = Map::new();
                rout.insert("key".into(), json!(key));
                rout.insert("name".into(), json!(rname));
                rout.insert("agent".into(), json!(agent));
                rout.insert("prompt".into(), json!(prompt));
                rout.insert("runOn".into(), json!(run_on));
                rout.insert("schedule".into(), schedule);
                rout.insert("durationMinutes".into(), json!(duration));
                if let Some(tv) = robj.get("timeoutMinutes") {
                    let t = req_int_range(Some(tv), &format!("{rp}.timeoutMinutes"), 5, 1440)?;
                    rout.insert("timeoutMinutes".into(), json!(t));
                }
                if let Some(ov) = robj.get("overlap") {
                    let s = ov.as_str().unwrap_or("");
                    if !matches!(s, "skip" | "queue") {
                        return Err(PackageFormatError::invalid(format!(
                            "{rp}.overlap is invalid"
                        )));
                    }
                    rout.insert("overlap".into(), json!(s));
                }
                rout.insert("enabledAfterInstall".into(), Value::Bool(false));
                list.push(Value::Object(rout));
            }
            Some(list)
        }
    };

    let playbooks = parse_playbooks(pkg.get("playbooks"))?;
    let skills_entries = match pkg.get("skills") {
        None => None,
        Some(sv) => {
            let Some(sobj) = sv.as_object() else {
                return Err(PackageFormatError::invalid("package.skills is invalid"));
            };
            if sobj.get("version").and_then(Value::as_i64) != Some(1) {
                return Err(PackageFormatError::invalid(
                    "package.skills.version is invalid",
                ));
            }
            let Some(arr) = sobj.get("entries").and_then(Value::as_array) else {
                return Err(PackageFormatError::invalid(
                    "package.skills.entries is required",
                ));
            };
            if arr.is_empty() || arr.len() > PACKAGE_V1_MAX_SKILLS {
                return Err(PackageFormatError::invalid(
                    "package.skills.entries is invalid",
                ));
            }
            let mut entries = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                entries.push(parse_portable_skill(item, i)?);
            }
            Some(entries)
        }
    };
    let examples = parse_examples(pkg.get("examples"))?;

    // checkV1References
    let agent_keys = unique_keys(
        agents
            .iter()
            .filter_map(|a| a.get("key").and_then(Value::as_str)),
        "agent",
    )?;
    let pb_keys = unique_keys(
        playbooks
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|p| p.get("key").and_then(Value::as_str)),
        "playbook",
    )?;
    let sk_keys = unique_keys(
        skills_entries
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|s| s.get("name").and_then(Value::as_str)),
        "skill",
    )?;
    unique_keys(
        rooms
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|r| r.get("key").and_then(Value::as_str)),
        "room",
    )?;
    unique_keys(
        routines
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|r| r.get("key").and_then(Value::as_str)),
        "routine",
    )?;
    if let Some(ref c) = chief
        && !agent_keys.contains(c.as_str())
    {
        return Err(PackageFormatError::invalid(format!(
            "Unknown Chief of Staff: {c}"
        )));
    }
    let mut referenced_skills = HashSet::new();
    for agent in &agents {
        let akey = agent.get("key").and_then(Value::as_str).unwrap_or("");
        if let Some(pbs) = agent.get("playbooks").and_then(Value::as_array) {
            for pb in pbs.iter().filter_map(Value::as_str) {
                if !pb_keys.contains(pb) {
                    return Err(PackageFormatError::invalid(format!(
                        "Agent {akey} references unknown playbook: {pb}"
                    )));
                }
            }
        }
        if let Some(sks) = agent.get("skills").and_then(Value::as_array) {
            let unique_agent_sk = unique_keys(
                sks.iter().filter_map(Value::as_str),
                &format!("skill in agent {akey}"),
            )?;
            for sk in unique_agent_sk {
                if !sk_keys.contains(sk) {
                    return Err(PackageFormatError::invalid(format!(
                        "Agent {akey} references unknown skill: {sk}"
                    )));
                }
                referenced_skills.insert(sk.to_owned());
            }
        }
    }
    if let Some(ref entries) = skills_entries {
        check_skill_entries(entries)?;
        for entry in entries {
            let sname = entry.get("name").and_then(Value::as_str).unwrap_or("");
            if !referenced_skills.contains(sname) {
                return Err(PackageFormatError::invalid(format!(
                    "Skill {sname} is not referenced by an agent"
                )));
            }
        }
    }
    for room in rooms.as_deref().unwrap_or(&[]) {
        let rkey = room.get("key").and_then(Value::as_str).unwrap_or("");
        let mems = room
            .get("members")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_default();
        let mem_set = unique_keys(mems.iter().copied(), &format!("member in room {rkey}"))?;
        for m in &mem_set {
            if !agent_keys.contains(m) {
                return Err(PackageFormatError::invalid(format!(
                    "Room {rkey} references unknown agent: {m}"
                )));
            }
        }
        if let Some(resp) = room.get("defaultResponder").and_then(Value::as_object) {
            let rk = resp.get("kind").and_then(Value::as_str).unwrap_or("");
            if matches!(rk, "agent" | "auto")
                && let Some(ak) = resp.get("agent").and_then(Value::as_str)
                && !mem_set.contains(ak)
            {
                return Err(PackageFormatError::invalid(format!(
                    "Room {rkey} has an unknown default responder"
                )));
            }
        }
    }
    for routine in routines.as_deref().unwrap_or(&[]) {
        let rkey = routine.get("key").and_then(Value::as_str).unwrap_or("");
        let agent = routine.get("agent").and_then(Value::as_str).unwrap_or("");
        if !agent_keys.contains(agent) {
            return Err(PackageFormatError::invalid(format!(
                "Routine {rkey} references unknown agent: {agent}"
            )));
        }
    }

    // upgradeV1 -> v2
    let mut author = Map::new();
    author.insert("name".into(), json!(author_name));
    if let Some(u) = author_url {
        author.insert("url".into(), json!(u));
    }
    let mut team = Map::new();
    team.insert("name".into(), json!(trim(&slice_utf16(&name, 0, 60))));
    if let Some(leader) = chief {
        team.insert("leader".into(), json!(leader));
    }
    let mut v2_pkg = Map::new();
    v2_pkg.insert("id".into(), json!(id));
    v2_pkg.insert("release".into(), json!(normalize_v1_release(&release)));
    v2_pkg.insert("name".into(), json!(name));
    v2_pkg.insert("tagline".into(), json!(tagline));
    v2_pkg.insert("summary".into(), json!(summary));
    v2_pkg.insert("category".into(), json!(category));
    v2_pkg.insert("author".into(), Value::Object(author));
    v2_pkg.insert("license".into(), json!(license));
    if let Some(Value::Bool(f)) = pkg.get("featured") {
        v2_pkg.insert("featured".into(), Value::Bool(*f));
    }
    if let Some(tags) = pkg.get("tags") {
        v2_pkg.insert("tags".into(), tags.clone());
    }
    v2_pkg.insert("outcomes".into(), Value::Array(outcomes));
    v2_pkg.insert("setupMinutes".into(), json!(setup_minutes));
    v2_pkg.insert("requirements".into(), requirements);
    v2_pkg.insert("team".into(), Value::Object(team));
    v2_pkg.insert("agents".into(), Value::Array(agents));
    if let Some(r) = rooms {
        v2_pkg.insert("rooms".into(), Value::Array(r));
    }
    if let Some(r) = routines {
        v2_pkg.insert("routines".into(), Value::Array(r));
    }
    if let Some(p) = playbooks {
        v2_pkg.insert("playbooks".into(), Value::Array(p));
    }
    if let Some(s) = skills_entries {
        v2_pkg.insert("skills".into(), json!({ "version": 1, "entries": s }));
    }
    if let Some(e) = examples {
        v2_pkg.insert("examples".into(), Value::Array(e));
    }
    validate_v2(&json!({
        "format": PACKAGE_FORMAT,
        "version": PACKAGE_V2_VERSION,
        "package": Value::Object(v2_pkg),
    }))
}

fn validate_v2(source: &Value) -> Result<Value, PackageFormatError> {
    let Some(root) = source.as_object() else {
        return Err(PackageFormatError::new(
            PackageErrorCode::NotAPackage,
            "This is not an OpenMaus package",
        ));
    };
    if root.get("format").and_then(Value::as_str) != Some(PACKAGE_FORMAT) {
        return Err(PackageFormatError::invalid(
            "This is not an OpenMaus package",
        ));
    }
    let version = root.get("version").and_then(Value::as_i64).unwrap_or(-1);
    if version != PACKAGE_V2_VERSION && version != PACKAGE_VERSION {
        return Err(PackageFormatError::invalid(
            "Package version is not supported",
        ));
    }
    let Some(pkg) = root.get("package").and_then(Value::as_object) else {
        return Err(PackageFormatError::invalid("package is required"));
    };

    let id = req_text(pkg.get("id"), "package.id", 80)?;
    if !is_slug_str(&id) {
        return Err(PackageFormatError::invalid(
            "package.id must be a lowercase slug",
        ));
    }
    let Some(release_raw) = pkg.get("release").and_then(Value::as_str) else {
        return Err(PackageFormatError::invalid("package.release must be text"));
    };
    if !is_semver_str(release_raw) {
        return Err(PackageFormatError::invalid(
            "package.release must be a version like 1.2.3",
        ));
    }
    let name = req_text(pkg.get("name"), "package.name", 100)?;
    let tagline = req_text(pkg.get("tagline"), "package.tagline", 160)?;
    let summary = req_text(pkg.get("summary"), "package.summary", 2_000)?;
    let notes = opt_text(pkg.get("notes"), "package.notes", RELEASE_NOTES_MAX)?;
    let category = req_text(pkg.get("category"), "package.category", 80)?;
    let Some(author_obj) = pkg.get("author").and_then(Value::as_object) else {
        return Err(PackageFormatError::invalid("package.author is required"));
    };
    let author_name = req_text(author_obj.get("name"), "package.author.name", 100)?;
    let author_url = opt_text(author_obj.get("url"), "package.author.url", 500)?;
    let license = req_text(pkg.get("license"), "package.license", 80)?;

    let featured = match pkg.get("featured") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return Err(PackageFormatError::invalid(
                "package.featured must be boolean",
            ));
        }
    };
    let tags = match pkg.get("tags") {
        None => None,
        Some(tv) => {
            let Some(arr) = tv.as_array() else {
                return Err(PackageFormatError::invalid("package.tags is invalid"));
            };
            if arr.len() > 30 {
                return Err(PackageFormatError::invalid(
                    "package.tags has too many items",
                ));
            }
            let mut list = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                list.push(Value::String(req_text(
                    Some(item),
                    &format!("package.tags[{i}]"),
                    80,
                )?));
            }
            Some(list)
        }
    };
    let Some(outcomes_arr) = pkg.get("outcomes").and_then(Value::as_array) else {
        return Err(PackageFormatError::invalid("package.outcomes is required"));
    };
    if outcomes_arr.is_empty() || outcomes_arr.len() > 12 {
        return Err(PackageFormatError::invalid("package.outcomes is invalid"));
    }
    let mut outcomes = Vec::with_capacity(outcomes_arr.len());
    for (i, ov) in outcomes_arr.iter().enumerate() {
        outcomes.push(Value::String(req_text(
            Some(ov),
            &format!("package.outcomes[{i}]"),
            240,
        )?));
    }
    let setup_minutes = req_int_range(pkg.get("setupMinutes"), "package.setupMinutes", 1, 240)?;

    let publisher = match pkg.get("publisher") {
        None => None,
        Some(pv) => {
            let Some(pobj) = pv.as_object() else {
                return Err(PackageFormatError::invalid("package.publisher is invalid"));
            };
            let Some(org) = pobj.get("organization").and_then(Value::as_str) else {
                return Err(PackageFormatError::invalid(
                    "package.publisher.organization must be text",
                ));
            };
            if !is_org_slug(org) {
                return Err(PackageFormatError::invalid(
                    "package.publisher.organization must be an organization's short name",
                ));
            }
            let pname = req_text(pobj.get("name"), "package.publisher.name", 100)?;
            Some(json!({ "organization": org, "name": pname }))
        }
    };

    let requirements = parse_requirements(pkg.get("requirements"), "package.requirements")?;

    let team = match pkg.get("team") {
        None => None,
        Some(tv) => {
            let Some(tobj) = tv.as_object() else {
                return Err(PackageFormatError::invalid("team is invalid"));
            };
            let tname = req_text(tobj.get("name"), "team.name", 60)?;
            let mut tout = Map::new();
            tout.insert("name".into(), json!(tname));
            if let Some(bv) = tobj.get("brief") {
                let Some(b) = bv.as_str() else {
                    return Err(PackageFormatError::invalid("team.brief must be text"));
                };
                if b.len() > TEAM_BRIEF_MAX_BYTES {
                    return Err(PackageFormatError::invalid(format!(
                        "team.brief must be at most {TEAM_BRIEF_MAX_BYTES} bytes"
                    )));
                }
                tout.insert("brief".into(), json!(b));
            }
            if let Some(lv) = tobj.get("leader") {
                let l = req_text(Some(lv), "team.leader", 64)?;
                if !is_key_str(&l) {
                    return Err(PackageFormatError::invalid(
                        "team.leader may only contain lowercase letters, numbers, - and _",
                    ));
                }
                tout.insert("leader".into(), json!(l));
            }
            Some(Value::Object(tout))
        }
    };

    let agents_raw = match pkg.get("agents") {
        None => &[][..],
        Some(Value::Array(arr)) => arr.as_slice(),
        Some(_) => return Err(PackageFormatError::invalid("agents is invalid")),
    };
    if agents_raw.len() > 200 {
        return Err(PackageFormatError::invalid("agents has too many items"));
    }
    let mut agents = Vec::with_capacity(agents_raw.len());
    for (i, av) in agents_raw.iter().enumerate() {
        let Some(aobj) = av.as_object() else {
            return Err(PackageFormatError::invalid(format!(
                "agents[{i}] is invalid"
            )));
        };
        let label = aobj
            .get("key")
            .and_then(Value::as_str)
            .map(trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| i.to_string());
        let ap = format!("agents[{label}]");
        let key = req_text(aobj.get("key"), &format!("{ap}.key"), 64)?;
        if !is_key_str(&key) {
            return Err(PackageFormatError::invalid(format!(
                "{ap}.key may only contain lowercase letters, numbers, - and _"
            )));
        }
        let aname = req_one_line(aobj.get("name"), &format!("{ap}.name"), 100)?;
        let title = opt_one_line(aobj.get("title"), &format!("{ap}.title"), 200)?;
        let description = opt_text(aobj.get("description"), &format!("{ap}.description"), 4_000)?;
        let soul = match aobj.get("soul") {
            None => None,
            Some(Value::String(s)) => {
                if s.len() > SOUL_MAX_BYTES {
                    return Err(PackageFormatError::invalid(format!(
                        "{ap}.soul standing instructions must be at most {SOUL_MAX_BYTES} bytes"
                    )));
                }
                Some(s.clone())
            }
            Some(_) => {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.soul must be text"
                )));
            }
        };
        let appearance =
            parse_appearance(aobj.get("appearance"), &format!("{ap}.appearance"), true)?;
        let mut aout = Map::new();
        aout.insert("key".into(), json!(key));
        aout.insert("name".into(), json!(aname));
        if let Some(t) = title {
            aout.insert("title".into(), json!(t));
        }
        if let Some(d) = description {
            aout.insert("description".into(), json!(d));
        }
        if let Some(s) = soul {
            aout.insert("soul".into(), json!(s));
        }
        aout.insert("appearance".into(), appearance);
        if let Some(app_val) = aobj.get("approval") {
            let s = app_val.as_str().unwrap_or("");
            if !matches!(s, "ask" | "auto") {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.approval must be ask or auto"
                )));
            }
            aout.insert("approval".into(), json!(s));
        }
        if let Some(rbs) = aobj.get("recordBrowserSteps") {
            let Some(b) = rbs.as_bool() else {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.recordBrowserSteps must be boolean"
                )));
            };
            aout.insert("recordBrowserSteps".into(), Value::Bool(b));
        }
        if let Some(pbv) = aobj.get("playbooks") {
            let Some(pba) = pbv.as_array() else {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.playbooks is invalid"
                )));
            };
            if pba.len() > 40 {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.playbooks has too many items"
                )));
            }
            let mut pbs = Vec::with_capacity(pba.len());
            for (pi, item) in pba.iter().enumerate() {
                let k = req_text(Some(item), &format!("{ap}.playbooks[{pi}]"), 64)?;
                if !is_key_str(&k) {
                    return Err(PackageFormatError::invalid(format!(
                        "{ap}.playbooks[{pi}] may only contain lowercase letters, numbers, - and _"
                    )));
                }
                pbs.push(Value::String(k));
            }
            aout.insert("playbooks".into(), Value::Array(pbs));
        }
        if let Some(skv) = aobj.get("skills") {
            let Some(ska) = skv.as_array() else {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.skills is invalid"
                )));
            };
            if ska.len() > AGENT_MAX_SKILLS {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.skills has too many items"
                )));
            }
            let mut sks = Vec::with_capacity(ska.len());
            for (si, item) in ska.iter().enumerate() {
                let s = req_text(Some(item), &format!("{ap}.skills[{si}]"), 64)?;
                if !is_skill_name(&s) {
                    return Err(PackageFormatError::invalid(format!(
                        "{ap}.skills[{si}] must be a lowercase skill name"
                    )));
                }
                sks.push(Value::String(s));
            }
            aout.insert("skills".into(), Value::Array(sks));
        }
        if let Some(cv) = aobj.get("connections") {
            let Some(ca) = cv.as_array() else {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.connections is invalid"
                )));
            };
            if ca.len() > PACKAGE_MAX_CONNECTIONS {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.connections has too many items"
                )));
            }
            let mut cs = Vec::with_capacity(ca.len());
            for (ci, item) in ca.iter().enumerate() {
                let Some(s) = item.as_str() else {
                    return Err(PackageFormatError::invalid(format!(
                        "{ap}.connections[{ci}] must be text"
                    )));
                };
                if !is_conn_key(s) {
                    return Err(PackageFormatError::invalid(format!(
                        "{ap}.connections[{ci}] must be 1-28 lowercase letters, numbers, - or _, starting with a letter"
                    )));
                }
                cs.push(Value::String(s.to_owned()));
            }
            aout.insert("connections".into(), Value::Array(cs));
        }
        if let Some(seed) = parse_seed(aobj.get("seed"), &format!("{ap}.seed"))? {
            aout.insert("seed".into(), seed);
        }
        if let Some(tv) = aobj.get("tools") {
            let Some(tobj) = tv.as_object() else {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.tools is invalid"
                )));
            };
            let Some(off_arr) = tobj.get("off").and_then(Value::as_array) else {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.tools.off is required"
                )));
            };
            if off_arr.len() > 20 {
                return Err(PackageFormatError::invalid(format!(
                    "{ap}.tools.off has too many items"
                )));
            }
            let mut seen = HashSet::new();
            let mut filtered = Vec::new();
            for (ti, item) in off_arr.iter().enumerate() {
                let Some(s) = item.as_str() else {
                    return Err(PackageFormatError::invalid(format!(
                        "{ap}.tools.off[{ti}] must be text"
                    )));
                };
                if utf16_len(s) > 40 {
                    return Err(PackageFormatError::invalid(format!(
                        "{ap}.tools.off[{ti}] is too long"
                    )));
                }
                if is_tool_group(s) && seen.insert(s.to_owned()) {
                    filtered.push(Value::String(s.to_owned()));
                }
            }
            aout.insert("tools".into(), json!({ "off": filtered }));
        }
        agents.push(Value::Object(aout));
    }

    let rooms = match pkg.get("rooms") {
        None => None,
        Some(rv) => {
            let Some(arr) = rv.as_array() else {
                return Err(PackageFormatError::invalid("rooms is invalid"));
            };
            if arr.len() > 30 {
                return Err(PackageFormatError::invalid("rooms has too many items"));
            }
            let mut list = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                list.push(parse_room(item, i)?);
            }
            Some(list)
        }
    };

    let routines = match pkg.get("routines") {
        None => None,
        Some(rv) => {
            let Some(arr) = rv.as_array() else {
                return Err(PackageFormatError::invalid("routines is invalid"));
            };
            if arr.len() > 50 {
                return Err(PackageFormatError::invalid("routines has too many items"));
            }
            let mut list = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                let Some(robj) = item.as_object() else {
                    return Err(PackageFormatError::invalid(format!(
                        "routines[{i}] is invalid"
                    )));
                };
                let label = robj
                    .get("key")
                    .and_then(Value::as_str)
                    .map(trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| i.to_string());
                let rp = format!("routines[{label}]");
                let key = req_text(robj.get("key"), &format!("{rp}.key"), 64)?;
                if !is_key_str(&key) {
                    return Err(PackageFormatError::invalid(format!(
                        "{rp}.key may only contain lowercase letters, numbers, - and _"
                    )));
                }
                let rname = req_text(robj.get("name"), &format!("{rp}.name"), 80)?;
                let agent = req_text(robj.get("agent"), &format!("{rp}.agent"), 64)?;
                if !is_key_str(&agent) {
                    return Err(PackageFormatError::invalid(format!(
                        "{rp}.agent may only contain lowercase letters, numbers, - and _"
                    )));
                }
                let room = match robj.get("room") {
                    None => None,
                    Some(rv) => {
                        let rk = req_text(Some(rv), &format!("{rp}.room"), 64)?;
                        if !is_key_str(&rk) {
                            return Err(PackageFormatError::invalid(format!(
                                "{rp}.room may only contain lowercase letters, numbers, - and _"
                            )));
                        }
                        Some(rk)
                    }
                };
                let prompt = req_text(robj.get("prompt"), &format!("{rp}.prompt"), 20_000)?;
                let run_on = robj.get("runOn").and_then(Value::as_str).unwrap_or("");
                if !matches!(run_on, "maus" | "cloud") {
                    return Err(PackageFormatError::invalid(format!(
                        "{rp}.runOn is invalid"
                    )));
                }
                let schedule =
                    parse_routine_schedule(robj.get("schedule"), &format!("{rp}.schedule"))?;
                let duration = req_int_range(
                    robj.get("durationMinutes"),
                    &format!("{rp}.durationMinutes"),
                    5,
                    240,
                )?;
                let Some(enabled_after) = robj.get("enabledAfterInstall").and_then(Value::as_bool)
                else {
                    return Err(PackageFormatError::invalid(format!(
                        "{rp}.enabledAfterInstall must be boolean"
                    )));
                };
                let mut rout = Map::new();
                rout.insert("key".into(), json!(key));
                rout.insert("name".into(), json!(rname));
                rout.insert("agent".into(), json!(agent));
                if let Some(rm) = room {
                    rout.insert("room".into(), json!(rm));
                }
                rout.insert("prompt".into(), json!(prompt));
                rout.insert("runOn".into(), json!(run_on));
                rout.insert("schedule".into(), schedule);
                rout.insert("durationMinutes".into(), json!(duration));
                if let Some(tv) = robj.get("timeoutMinutes") {
                    let t = req_int_range(Some(tv), &format!("{rp}.timeoutMinutes"), 1, 1440)?;
                    rout.insert("timeoutMinutes".into(), json!(t));
                }
                if let Some(ov) = robj.get("overlap") {
                    let s = ov.as_str().unwrap_or("");
                    if !matches!(s, "skip" | "queue") {
                        return Err(PackageFormatError::invalid(format!(
                            "{rp}.overlap is invalid"
                        )));
                    }
                    rout.insert("overlap".into(), json!(s));
                }
                if let Some(cv) = robj.get("continuity") {
                    let Some(b) = cv.as_bool() else {
                        return Err(PackageFormatError::invalid(format!(
                            "{rp}.continuity must be boolean"
                        )));
                    };
                    rout.insert("continuity".into(), Value::Bool(b));
                }
                if let Some(rv) = robj.get("runOnStartup") {
                    let Some(b) = rv.as_bool() else {
                        return Err(PackageFormatError::invalid(format!(
                            "{rp}.runOnStartup must be boolean"
                        )));
                    };
                    rout.insert("runOnStartup".into(), Value::Bool(b));
                }
                rout.insert("enabledAfterInstall".into(), Value::Bool(enabled_after));
                list.push(Value::Object(rout));
            }
            Some(list)
        }
    };

    let playbooks = parse_playbooks(pkg.get("playbooks"))?;

    let skills_entries = match pkg.get("skills") {
        None => None,
        Some(sv) => {
            let Some(sobj) = sv.as_object() else {
                return Err(PackageFormatError::invalid("package.skills is invalid"));
            };
            if sobj.get("version").and_then(Value::as_i64) != Some(1) {
                return Err(PackageFormatError::invalid(
                    "package.skills.version is invalid",
                ));
            }
            let Some(arr) = sobj.get("entries").and_then(Value::as_array) else {
                return Err(PackageFormatError::invalid(
                    "package.skills.entries is required",
                ));
            };
            if arr.is_empty() || arr.len() > PACKAGE_MAX_SKILLS {
                return Err(PackageFormatError::invalid(
                    "package.skills.entries is invalid",
                ));
            }
            let mut entries = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                entries.push(parse_portable_skill(item, i)?);
            }
            Some(entries)
        }
    };

    let presets = match pkg.get("presets") {
        None => None,
        Some(pv) => {
            let Some(arr) = pv.as_array() else {
                return Err(PackageFormatError::invalid("presets is invalid"));
            };
            if arr.len() > PACKAGE_MAX_PRESETS {
                return Err(PackageFormatError::invalid("presets has too many items"));
            }
            let mut list = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                let Some(pobj) = item.as_object() else {
                    return Err(PackageFormatError::invalid(format!(
                        "presets[{i}] is invalid"
                    )));
                };
                let label = pobj
                    .get("key")
                    .and_then(Value::as_str)
                    .map(trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| i.to_string());
                let pp = format!("presets[{label}]");
                let key = req_text(pobj.get("key"), &format!("{pp}.key"), 64)?;
                if !is_key_str(&key) {
                    return Err(PackageFormatError::invalid(format!(
                        "{pp}.key may only contain lowercase letters, numbers, - and _"
                    )));
                }
                let pname = req_one_line(pobj.get("name"), &format!("{pp}.name"), 100)?;
                let desc = opt_text(pobj.get("description"), &format!("{pp}.description"), 300)?;
                let Some(bot_obj) = pobj.get("bot").and_then(Value::as_object) else {
                    return Err(PackageFormatError::invalid(format!("{pp}.bot is required")));
                };
                let mut bout = Map::new();
                if let Some(bn) = opt_one_line(bot_obj.get("name"), &format!("{pp}.bot.name"), 100)?
                {
                    bout.insert("name".into(), json!(bn));
                }
                if let Some(bt) =
                    opt_one_line(bot_obj.get("title"), &format!("{pp}.bot.title"), 200)?
                {
                    bout.insert("title".into(), json!(bt));
                }
                if let Some(bd) = opt_text(
                    bot_obj.get("description"),
                    &format!("{pp}.bot.description"),
                    4_000,
                )? {
                    bout.insert("description".into(), json!(bd));
                }
                if let Some(sv) = bot_obj.get("soul") {
                    let Some(s) = sv.as_str() else {
                        return Err(PackageFormatError::invalid(format!(
                            "{pp}.bot.soul must be text"
                        )));
                    };
                    if s.len() > SOUL_MAX_BYTES {
                        return Err(PackageFormatError::invalid(format!(
                            "{pp}.bot.soul standing instructions must be at most {SOUL_MAX_BYTES} bytes"
                        )));
                    }
                    bout.insert("soul".into(), json!(s));
                }
                if let Some(av) = bot_obj.get("appearance") {
                    bout.insert(
                        "appearance".into(),
                        parse_appearance(Some(av), &format!("{pp}.bot.appearance"), true)?,
                    );
                }
                let mut pout = Map::new();
                pout.insert("key".into(), json!(key));
                pout.insert("name".into(), json!(pname));
                if let Some(d) = desc {
                    pout.insert("description".into(), json!(d));
                }
                pout.insert("bot".into(), Value::Object(bout));
                if let Some(pbv) = pobj.get("playbooks") {
                    let Some(pba) = pbv.as_array() else {
                        return Err(PackageFormatError::invalid(format!(
                            "{pp}.playbooks is invalid"
                        )));
                    };
                    if pba.len() > 40 {
                        return Err(PackageFormatError::invalid(format!(
                            "{pp}.playbooks has too many items"
                        )));
                    }
                    let mut pbs = Vec::with_capacity(pba.len());
                    for (pi, pitem) in pba.iter().enumerate() {
                        let k = req_text(Some(pitem), &format!("{pp}.playbooks[{pi}]"), 64)?;
                        if !is_key_str(&k) {
                            return Err(PackageFormatError::invalid(format!(
                                "{pp}.playbooks[{pi}] may only contain lowercase letters, numbers, - and _"
                            )));
                        }
                        pbs.push(Value::String(k));
                    }
                    pout.insert("playbooks".into(), Value::Array(pbs));
                }
                if let Some(skv) = pobj.get("skills") {
                    let Some(ska) = skv.as_array() else {
                        return Err(PackageFormatError::invalid(format!(
                            "{pp}.skills is invalid"
                        )));
                    };
                    if ska.len() > AGENT_MAX_SKILLS {
                        return Err(PackageFormatError::invalid(format!(
                            "{pp}.skills has too many items"
                        )));
                    }
                    let mut sks = Vec::with_capacity(ska.len());
                    for (si, sitem) in ska.iter().enumerate() {
                        let s = req_text(Some(sitem), &format!("{pp}.skills[{si}]"), 64)?;
                        if !is_skill_name(&s) {
                            return Err(PackageFormatError::invalid(format!(
                                "{pp}.skills[{si}] must be a lowercase skill name"
                            )));
                        }
                        sks.push(Value::String(s));
                    }
                    pout.insert("skills".into(), Value::Array(sks));
                }
                if let Some(seed) = parse_seed(pobj.get("seed"), &format!("{pp}.seed"))? {
                    pout.insert("seed".into(), seed);
                }
                list.push(Value::Object(pout));
            }
            Some(list)
        }
    };

    let connections = match pkg.get("connections") {
        None => None,
        Some(cv) => {
            let Some(arr) = cv.as_array() else {
                return Err(PackageFormatError::invalid("connections is invalid"));
            };
            if arr.len() > PACKAGE_MAX_CONNECTIONS {
                return Err(PackageFormatError::invalid(
                    "connections has too many items",
                ));
            }
            let mut list = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                let Some(cobj) = item.as_object() else {
                    return Err(PackageFormatError::invalid(format!(
                        "connections[{i}] is invalid"
                    )));
                };
                let label_k = cobj
                    .get("key")
                    .and_then(Value::as_str)
                    .map(trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| i.to_string());
                let cp = format!("connections[{label_k}]");
                let Some(ckey) = cobj.get("key").and_then(Value::as_str) else {
                    return Err(PackageFormatError::invalid(format!(
                        "{cp}.key must be text"
                    )));
                };
                if !is_conn_key(ckey) {
                    return Err(PackageFormatError::invalid(format!(
                        "{cp}.key must be 1-28 lowercase letters, numbers, - or _, starting with a letter"
                    )));
                }
                let clabel = req_text(cobj.get("label"), &format!("{cp}.label"), 100)?;
                let reason = req_text(cobj.get("reason"), &format!("{cp}.reason"), 240)?;
                let Some(mcp) = cobj.get("mcp").and_then(Value::as_object) else {
                    return Err(PackageFormatError::invalid(format!("{cp}.mcp is required")));
                };
                let transport = mcp.get("transport").and_then(Value::as_str).unwrap_or("");
                if !matches!(transport, "http" | "sse") {
                    return Err(PackageFormatError::invalid(format!(
                        "{cp}.mcp.transport must be http or sse; a package never carries a command to run"
                    )));
                }
                let url_str = req_text(mcp.get("url"), &format!("{cp}.mcp.url"), 2_000)?;
                let parsed_url = url::Url::parse(&url_str).ok();
                let proto_ok = parsed_url.as_ref().is_some_and(|u| {
                    u.scheme() == "https"
                        || (u.scheme() == "http" && u.host_str().is_some_and(is_loopback_host))
                });
                if !proto_ok {
                    return Err(PackageFormatError::invalid(format!(
                        "{cp}.mcp.url must be an https:// address (http:// only for this computer)"
                    )));
                }
                if parsed_url
                    .as_ref()
                    .is_some_and(|u| !u.username().is_empty() || u.password().is_some())
                {
                    return Err(PackageFormatError::invalid(format!(
                        "{cp}.mcp.url must not contain a user name or password"
                    )));
                }
                let Some(vnames_arr) = mcp.get("valueNames").and_then(Value::as_array) else {
                    return Err(PackageFormatError::invalid(format!(
                        "{cp}.mcp.valueNames is required"
                    )));
                };
                if vnames_arr.len() > 32 {
                    return Err(PackageFormatError::invalid(format!(
                        "{cp}.mcp.valueNames has too many items"
                    )));
                }
                let mut seen_hdrs = HashSet::new();
                let mut vnames = Vec::with_capacity(vnames_arr.len());
                for (hi, hv) in vnames_arr.iter().enumerate() {
                    let Some(h) = hv.as_str() else {
                        return Err(PackageFormatError::invalid(format!(
                            "{cp}.mcp.valueNames[{hi}] must be text"
                        )));
                    };
                    if !is_header_name(h) {
                        return Err(PackageFormatError::invalid(format!(
                            "{cp}.mcp.valueNames[{hi}] must be a valid header name"
                        )));
                    }
                    if !seen_hdrs.insert(h.to_lowercase()) {
                        return Err(PackageFormatError::invalid(format!(
                            "{cp}.mcp.valueNames must not repeat a header"
                        )));
                    }
                    vnames.push(Value::String(h.to_owned()));
                }
                list.push(json!({
                    "key": ckey,
                    "label": clabel,
                    "reason": reason,
                    "mcp": {
                        "transport": transport,
                        "url": url_str,
                        "valueNames": vnames,
                    }
                }));
            }
            Some(list)
        }
    };

    let examples = parse_examples(pkg.get("examples"))?;

    // checkV2References
    let is_team = !agents.is_empty();
    if is_team && team.is_none() {
        return Err(PackageFormatError::invalid(
            "A package with bots needs a team",
        ));
    }
    if !is_team {
        if team.is_some()
            || rooms.as_ref().is_some_and(|r| !r.is_empty())
            || routines.as_ref().is_some_and(|r| !r.is_empty())
        {
            return Err(PackageFormatError::invalid(
                "A package without bots cannot have a team, group chats or routines",
            ));
        }
        if skills_entries.as_ref().is_none_or(Vec::is_empty)
            && presets.as_ref().is_none_or(Vec::is_empty)
        {
            return Err(PackageFormatError::invalid(
                "A package without bots needs at least one skill or preset",
            ));
        }
    }

    let agent_keys = unique_keys(
        agents
            .iter()
            .filter_map(|a| a.get("key").and_then(Value::as_str)),
        "agent",
    )?;
    let room_keys = unique_keys(
        rooms
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|r| r.get("key").and_then(Value::as_str)),
        "room",
    )?;
    unique_keys(
        routines
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|r| r.get("key").and_then(Value::as_str)),
        "routine",
    )?;
    let pb_keys = unique_keys(
        playbooks
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|p| p.get("key").and_then(Value::as_str)),
        "playbook",
    )?;
    unique_keys(
        presets
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|p| p.get("key").and_then(Value::as_str)),
        "preset",
    )?;
    let conn_keys = unique_keys(
        connections
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|c| c.get("key").and_then(Value::as_str)),
        "connection",
    )?;
    let sk_keys = unique_keys(
        skills_entries
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|s| s.get("name").and_then(Value::as_str)),
        "skill",
    )?;

    if let Some(leader) = team
        .as_ref()
        .and_then(|t| t.get("leader"))
        .and_then(Value::as_str)
        && !agent_keys.contains(leader)
    {
        return Err(PackageFormatError::invalid(format!(
            "Unknown team leader: {leader}"
        )));
    }

    let check_assignments = |owner: &str, obj: &Obj| -> Result<(), PackageFormatError> {
        if let Some(pbs) = obj.get("playbooks").and_then(Value::as_array) {
            let set = unique_keys(
                pbs.iter().filter_map(Value::as_str),
                &format!("playbook in {owner}"),
            )?;
            for pb in set {
                if !pb_keys.contains(pb) {
                    return Err(PackageFormatError::invalid(format!(
                        "{owner} references unknown playbook: {pb}"
                    )));
                }
            }
        }
        if let Some(sks) = obj.get("skills").and_then(Value::as_array) {
            let set = unique_keys(
                sks.iter().filter_map(Value::as_str),
                &format!("skill in {owner}"),
            )?;
            for sk in set {
                if !sk_keys.contains(sk) {
                    return Err(PackageFormatError::invalid(format!(
                        "{owner} references unknown skill: {sk}"
                    )));
                }
            }
        }
        Ok(())
    };

    for agent in &agents {
        let aobj = agent.as_object().expect("agent object");
        let akey = aobj.get("key").and_then(Value::as_str).unwrap_or("");
        check_assignments(&format!("Agent {akey}"), aobj)?;
        if let Some(cs) = aobj.get("connections").and_then(Value::as_array) {
            let set = unique_keys(
                cs.iter().filter_map(Value::as_str),
                &format!("connection in agent {akey}"),
            )?;
            for c in set {
                if !conn_keys.contains(c) {
                    return Err(PackageFormatError::invalid(format!(
                        "Agent {akey} references unknown connection: {c}"
                    )));
                }
            }
        }
    }
    for preset in presets.as_deref().unwrap_or(&[]) {
        let pobj = preset.as_object().expect("preset object");
        let pkey = pobj.get("key").and_then(Value::as_str).unwrap_or("");
        check_assignments(&format!("Preset {pkey}"), pobj)?;
    }
    if let Some(ref entries) = skills_entries {
        check_skill_entries(entries)?;
    }

    let mut room_members: HashMap<&str, HashSet<&str>> = HashMap::new();
    for room in rooms.as_deref().unwrap_or(&[]) {
        let rkey = room.get("key").and_then(Value::as_str).unwrap_or("");
        let mems = room
            .get("members")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_default();
        let mem_set = unique_keys(mems.iter().copied(), &format!("member in room {rkey}"))?;
        for m in &mem_set {
            if !agent_keys.contains(m) {
                return Err(PackageFormatError::invalid(format!(
                    "Room {rkey} references unknown agent: {m}"
                )));
            }
        }
        if let Some(resp) = room.get("defaultResponder").and_then(Value::as_object) {
            let rk = resp.get("kind").and_then(Value::as_str).unwrap_or("");
            if matches!(rk, "agent" | "auto")
                && let Some(ak) = resp.get("agent").and_then(Value::as_str)
                && !mem_set.contains(ak)
            {
                return Err(PackageFormatError::invalid(format!(
                    "Room {rkey} has a default responder who is not a member: {ak}"
                )));
            }
        }
        room_members.insert(rkey, mem_set);
    }

    for routine in routines.as_deref().unwrap_or(&[]) {
        let rkey = routine.get("key").and_then(Value::as_str).unwrap_or("");
        let agent = routine.get("agent").and_then(Value::as_str).unwrap_or("");
        if !agent_keys.contains(agent) {
            return Err(PackageFormatError::invalid(format!(
                "Routine {rkey} references unknown agent: {agent}"
            )));
        }
        if let Some(rm) = routine.get("room").and_then(Value::as_str) {
            if !room_keys.contains(rm) {
                return Err(PackageFormatError::invalid(format!(
                    "Routine {rkey} references unknown group chat: {rm}"
                )));
            }
            if routine.get("runOn").and_then(Value::as_str) != Some("maus") {
                return Err(PackageFormatError::invalid(format!(
                    "Routine {rkey} is a group chat goal, which only runs on this computer"
                )));
            }
            if routine.get("continuity").and_then(Value::as_bool) == Some(true) {
                return Err(PackageFormatError::invalid(format!(
                    "Routine {rkey} is a group chat goal, which cannot carry continuity"
                )));
            }
            if !room_members.get(rm).is_some_and(|set| set.contains(agent)) {
                return Err(PackageFormatError::invalid(format!(
                    "Routine {rkey} is led by {agent}, who is not a member of group chat {rm}"
                )));
            }
        }
    }

    // Build normalized v2/v3 package object
    let mut author = Map::new();
    author.insert("name".into(), json!(author_name));
    if let Some(u) = author_url {
        author.insert("url".into(), json!(u));
    }
    let mut out_pkg = Map::new();
    out_pkg.insert("id".into(), json!(id));
    out_pkg.insert("release".into(), json!(release_raw));
    out_pkg.insert("name".into(), json!(name));
    out_pkg.insert("tagline".into(), json!(tagline));
    out_pkg.insert("summary".into(), json!(summary));
    if let Some(n) = notes {
        out_pkg.insert("notes".into(), json!(n));
    }
    out_pkg.insert("category".into(), json!(category));
    out_pkg.insert("author".into(), Value::Object(author));
    out_pkg.insert("license".into(), json!(license));
    if let Some(f) = featured {
        out_pkg.insert("featured".into(), Value::Bool(f));
    }
    if let Some(t) = tags {
        out_pkg.insert("tags".into(), Value::Array(t));
    }
    out_pkg.insert("outcomes".into(), Value::Array(outcomes));
    out_pkg.insert("setupMinutes".into(), json!(setup_minutes));
    if let Some(p) = publisher {
        out_pkg.insert("publisher".into(), p);
    }
    out_pkg.insert("requirements".into(), requirements);
    if let Some(t) = team {
        out_pkg.insert("team".into(), t);
    }
    out_pkg.insert("agents".into(), Value::Array(agents));
    if let Some(r) = rooms {
        out_pkg.insert("rooms".into(), Value::Array(r));
    }
    if let Some(r) = routines {
        out_pkg.insert("routines".into(), Value::Array(r));
    }
    if let Some(p) = playbooks {
        out_pkg.insert("playbooks".into(), Value::Array(p));
    }
    if let Some(s) = skills_entries {
        out_pkg.insert("skills".into(), json!({ "version": 1, "entries": s }));
    }
    if let Some(p) = presets {
        out_pkg.insert("presets".into(), Value::Array(p));
    }
    if let Some(c) = connections {
        out_pkg.insert("connections".into(), Value::Array(c));
    }
    if let Some(e) = examples {
        out_pkg.insert("examples".into(), Value::Array(e));
    }

    Ok(json!({
        "format": PACKAGE_FORMAT,
        "version": version,
        "package": Value::Object(out_pkg),
    }))
}

/// `parsePackageDocument(value, { trust })` (`shared/package-format.ts:773-797`).
pub(super) fn parse_package_document(
    value: &Value,
    trust_file: bool,
) -> Result<Value, PackageFormatError> {
    let mut doc = if let Value::String(markdown) = value {
        let v1 = parse_markdown_v1(markdown)?;
        parse_and_upgrade_v1(&v1)?
    } else {
        let Some(obj) = value.as_object() else {
            return Err(PackageFormatError::new(
                PackageErrorCode::NotAPackage,
                "This is not an OpenMaus package",
            ));
        };
        if obj.get("format").and_then(Value::as_str) != Some(PACKAGE_FORMAT) {
            return Err(PackageFormatError::new(
                PackageErrorCode::NotAPackage,
                "This is not an OpenMaus package",
            ));
        }
        let ver = obj.get("version").and_then(Value::as_i64);
        if let Some(v) = ver
            && v > PACKAGE_VERSION
        {
            return Err(PackageFormatError::new(
                PackageErrorCode::NewerVersion,
                NEWER_PACKAGE_MESSAGE,
            ));
        }
        if !matches!(
            ver,
            Some(PACKAGE_V1_VERSION | PACKAGE_V2_VERSION | PACKAGE_VERSION)
        ) {
            return Err(PackageFormatError::new(
                PackageErrorCode::UnsupportedVersion,
                "Package version is not supported",
            ));
        }
        if package_bytes(value) > PACKAGE_MAX_BYTES {
            return Err(PackageFormatError::new(
                PackageErrorCode::TooLarge,
                "This package is larger than 4 MB.",
            ));
        }
        if ver == Some(PACKAGE_V1_VERSION) {
            parse_and_upgrade_v1(value)?
        } else {
            validate_v2(value)?
        }
    };

    if trust_file && let Some(pkg) = doc.get_mut("package").and_then(Value::as_object_mut) {
        pkg.remove("publisher");
    }
    if package_bytes(&doc) > PACKAGE_MAX_BYTES {
        return Err(PackageFormatError::new(
            PackageErrorCode::TooLarge,
            "This package is larger than 4 MB.",
        ));
    }
    Ok(doc)
}

// ---- Package secret scanning / redaction (`shared/package-format.ts:871-940`) ---------------

const KEYED_LISTS: &[&str] = &[
    "agents",
    "rooms",
    "routines",
    "playbooks",
    "presets",
    "connections",
];

fn walk_text_mut<F>(val: &mut Value, part: &str, visit: &mut F)
where
    F: FnMut(&str, &str) -> Option<String>,
{
    static SKILL_FILE_PART: OnceLock<Regex> = OnceLock::new();
    match val {
        Value::String(s) => {
            if let Some(next) = visit(part, s)
                && next != *s
            {
                *s = next;
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                walk_text_mut(item, &format!("{part}[{index}]"), visit);
            }
        }
        Value::Object(map) => {
            let sf_re = SKILL_FILE_PART
                .get_or_init(|| Regex::new(r"^skills\[[^\]]*\]\.files\[\d+\]$").expect("sf"));
            let keys: Vec<String> = map.keys().cloned().collect();
            for name in keys {
                if (part.ends_with(".appearance.avatar") && name == "data")
                    || (name == "content" && sf_re.is_match(part))
                {
                    continue;
                }
                let child_part = if part.ends_with(".seed.memory") {
                    let quoted =
                        serde_json::to_string(&name).unwrap_or_else(|_| format!("\"{name}\""));
                    format!("{part}[{quoted}]")
                } else {
                    format!("{part}.{name}")
                };
                if let Some(child) = map.get_mut(&name) {
                    walk_text_mut(child, &child_part, visit);
                }
            }
        }
        _ => {}
    }
}

fn visit_package_text<F>(doc: &mut Value, mut visit: F)
where
    F: FnMut(&str, &str) -> Option<String>,
{
    let Some(pkg) = doc.get_mut("package").and_then(Value::as_object_mut) else {
        return;
    };
    let names: Vec<String> = pkg.keys().cloned().collect();
    for name in names {
        let Some(val) = pkg.get_mut(&name) else {
            continue;
        };
        if KEYED_LISTS.contains(&name.as_str()) {
            if let Some(arr) = val.as_array_mut() {
                for (index, item) in arr.iter_mut().enumerate() {
                    let id = item
                        .get("key")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| index.to_string());
                    let head = format!("{name}[{id}]");
                    if let Some(iobj) = item.as_object_mut() {
                        let fields: Vec<String> = iobj.keys().cloned().collect();
                        for field in fields {
                            if let Some(child) = iobj.get_mut(&field) {
                                walk_text_mut(child, &format!("{head}.{field}"), &mut visit);
                            }
                        }
                    } else {
                        walk_text_mut(item, &head, &mut visit);
                    }
                }
            }
        } else if name == "skills" {
            if let Some(entries) = val.get_mut("entries").and_then(Value::as_array_mut) {
                for (index, entry) in entries.iter_mut().enumerate() {
                    let id = entry
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| index.to_string());
                    let head = format!("skills[{id}]");
                    if let Some(eobj) = entry.as_object_mut() {
                        let fields: Vec<String> = eobj.keys().cloned().collect();
                        for field in fields {
                            if let Some(child) = eobj.get_mut(&field) {
                                walk_text_mut(child, &format!("{head}.{field}"), &mut visit);
                            }
                        }
                    }
                }
            }
        } else if name == "team" {
            if let Some(tobj) = val.as_object_mut() {
                let fields: Vec<String> = tobj.keys().cloned().collect();
                for field in fields {
                    if let Some(child) = tobj.get_mut(&field) {
                        walk_text_mut(child, &format!("team.{field}"), &mut visit);
                    }
                }
            }
        } else {
            walk_text_mut(val, &format!("package.{name}"), &mut visit);
        }
    }
}

pub(super) fn package_secret_findings(doc: &Value) -> Vec<String> {
    let mut copy = doc.clone();
    let mut parts = Vec::new();
    visit_package_text(&mut copy, |part, value| {
        if redact_secrets_in_text(value) != value {
            parts.push(part.to_owned());
        }
        None
    });
    parts
}

pub(super) fn redact_package_secrets(doc: &Value) -> (Value, Vec<String>) {
    let mut copy = doc.clone();
    let mut redacted = Vec::new();
    visit_package_text(&mut copy, |part, value| {
        let next = redact_secrets_in_text(value);
        if next == value {
            None
        } else {
            redacted.push(part.to_owned());
            Some(next)
        }
    });
    (copy, redacted)
}

pub(super) fn without_skill_files(doc: &Value) -> Value {
    let mut copy = doc.clone();
    if let Some(entries) = copy
        .get_mut("package")
        .and_then(|p| p.get_mut("skills"))
        .and_then(|s| s.get_mut("entries"))
        .and_then(Value::as_array_mut)
    {
        for entry in entries {
            if let Some(obj) = entry.as_object_mut() {
                obj.remove("files");
            }
        }
    }
    copy
}

// ---- Legacy team manifest (`server/team-manifest.ts`) ---------------------------------------

pub(super) fn parse_team_manifest(value: &Value) -> Result<Value, String> {
    let Some(root) = value.as_object() else {
        return Err("Team file version is not supported".to_owned());
    };
    // Discriminated union on `version` (`1` | `2`) checks `version` first!
    let version = match root.get("version").and_then(Value::as_i64) {
        Some(1) => 1i64,
        Some(2) => 2i64,
        _ => return Err("Team file version is not supported".to_owned()),
    };
    if root.get("format").and_then(Value::as_str) != Some(TEAM_MANIFEST_FORMAT) {
        return Err("This is not an OpenMaus team file".to_owned());
    }
    let Some(team) = root.get("team").and_then(Value::as_object) else {
        let got = match root.get("team") {
            None => "undefined",
            Some(Value::Null) => "null",
            Some(Value::Bool(_)) => "boolean",
            Some(Value::Number(_)) => "number",
            Some(Value::String(_)) => "string",
            Some(Value::Array(_)) => "array",
            Some(Value::Object(_)) => "object",
        };
        return Err(format!(
            "team Invalid input: expected object, received {got}"
        ));
    };
    let tname = req_text(team.get("name"), "team.name", 100).map_err(|e| e.message)?;
    let tdesc =
        opt_text(team.get("description"), "team.description", 2_000).map_err(|e| e.message)?;
    let Some(mem_arr) = team.get("members").and_then(Value::as_array) else {
        return Err("team.members is required".to_owned());
    };
    if mem_arr.is_empty() {
        return Err("A team needs at least one member".to_owned());
    }
    if mem_arr.len() > MAX_TEAM_MEMBERS {
        return Err(format!(
            "A team can have at most {MAX_TEAM_MEMBERS} members"
        ));
    }

    let mut seen_keys = HashSet::new();
    let mut members = Vec::with_capacity(mem_arr.len());
    for (i, item) in mem_arr.iter().enumerate() {
        let mp = format!("team.members.{i}");
        let Some(mobj) = item.as_object() else {
            return Err(format!("{mp} is invalid"));
        };
        let key = req_text(mobj.get("key"), &format!("{mp}.key"), 64).map_err(|e| e.message)?;
        if !is_key_str(&key) {
            return Err(format!(
                "{mp}.key may only contain lowercase letters, numbers, - and _"
            ));
        }
        if !seen_keys.insert(key.clone()) {
            return Err(format!("Duplicate member key: {key}"));
        }
        let mname =
            req_text(mobj.get("name"), &format!("{mp}.name"), 100).map_err(|e| e.message)?;
        let title =
            opt_text(mobj.get("title"), &format!("{mp}.title"), 200).map_err(|e| e.message)?;
        let description = opt_text(mobj.get("description"), &format!("{mp}.description"), 4_000)
            .map_err(|e| e.message)?;
        let soul = match mobj.get("soul") {
            None => None,
            Some(Value::String(s)) => {
                if s.len() > SOUL_MAX_BYTES {
                    return Err(format!(
                        "standing instructions must be at most {SOUL_MAX_BYTES} bytes"
                    ));
                }
                Some(s.clone())
            }
            Some(_) => return Err(format!("{mp}.soul must be text")),
        };
        let appearance =
            parse_appearance(mobj.get("appearance"), &format!("{mp}.appearance"), false)
                .map_err(|e| e.message)?;
        let mut mout = Map::new();
        mout.insert("key".into(), json!(key));
        mout.insert("name".into(), json!(mname));
        mout.insert("title".into(), json!(title.unwrap_or_default()));
        mout.insert("description".into(), json!(description.unwrap_or_default()));
        if let Some(s) = soul {
            mout.insert("soul".into(), json!(s));
        }
        mout.insert("appearance".into(), appearance);
        members.push(Value::Object(mout));
    }

    let mut out_team = Map::new();
    out_team.insert("name".into(), json!(tname));
    if let Some(d) = tdesc {
        out_team.insert("description".into(), json!(d));
    }
    out_team.insert("members".into(), Value::Array(members));

    if version == 1 {
        let Some(room) = team.get("room").and_then(Value::as_object) else {
            let got = match team.get("room") {
                None => "undefined",
                Some(Value::Null) => "null",
                Some(Value::Bool(_)) => "boolean",
                Some(Value::Number(_)) => "number",
                Some(Value::String(_)) => "string",
                Some(Value::Array(_)) => "array",
                Some(Value::Object(_)) => "object",
            };
            return Err(format!(
                "team.room Invalid input: expected object, received {got}"
            ));
        };
        let rname = req_text(room.get("name"), "team.room.name", 100).map_err(|e| e.message)?;
        let bulletin =
            opt_text(room.get("bulletin"), "team.room.bulletin", 12_000).map_err(|e| e.message)?;
        let Some(resp) = room.get("defaultResponder").and_then(Value::as_object) else {
            return Err("team.room.defaultResponder is required".to_owned());
        };
        let rkind = resp.get("kind").and_then(Value::as_str).unwrap_or("");
        let default_responder = match rkind {
            "member" => {
                let m = req_text(resp.get("member"), "team.room.defaultResponder.member", 64)
                    .map_err(|e| e.message)?;
                if !seen_keys.contains(&m) {
                    return Err(format!("Unknown default responder: {m}"));
                }
                json!({ "kind": "member", "member": m })
            }
            "everyone" => json!({ "kind": "everyone" }),
            "mentions" => json!({ "kind": "mentions" }),
            "auto" => {
                let mut r = Map::new();
                r.insert("kind".into(), json!("auto"));
                if let Some(mv) = resp.get("member") {
                    let m = req_text(Some(mv), "team.room.defaultResponder.member", 64)
                        .map_err(|e| e.message)?;
                    if !seen_keys.contains(&m) {
                        return Err(format!("Unknown default responder: {m}"));
                    }
                    r.insert("member".into(), json!(m));
                }
                Value::Object(r)
            }
            _ if resp.get("kind").is_some_and(Value::is_string) => json!({ "kind": "mentions" }),
            _ => return Err("team.room.defaultResponder is invalid".to_owned()),
        };
        out_team.insert(
            "room".into(),
            json!({
                "name": rname,
                "bulletin": bulletin.unwrap_or_default(),
                "defaultResponder": default_responder,
            }),
        );
    }

    Ok(json!({
        "format": TEAM_MANIFEST_FORMAT,
        "version": version,
        "team": Value::Object(out_team),
    }))
}

// ---- Template details (`shared/share-details.ts`) -------------------------------------------

pub(super) fn package_details(doc: &Value, scope: Option<&str>) -> Value {
    let pkg = doc.get("package").and_then(Value::as_object);
    let agents = pkg
        .and_then(|p| p.get("agents"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let rooms = pkg
        .and_then(|p| p.get("rooms"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let resolved_scope = scope.unwrap_or(if agents.len() == 1 && rooms.is_empty() {
        "bot"
    } else {
        "department"
    });
    let names: HashMap<&str, &str> = agents
        .iter()
        .filter_map(|a| {
            Some((
                a.get("key").and_then(Value::as_str)?,
                a.get("name").and_then(Value::as_str)?,
            ))
        })
        .collect();
    let referenced: HashSet<&str> = agents
        .iter()
        .flat_map(|a| {
            a.get("skills")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        })
        .collect();
    let leader = pkg
        .and_then(|p| p.get("team"))
        .and_then(|t| t.get("leader"))
        .and_then(Value::as_str);

    let bots: Vec<Value> = agents
        .iter()
        .map(|agent| {
            let key = agent.get("key").and_then(Value::as_str).unwrap_or("");
            let name = agent.get("name").and_then(Value::as_str).unwrap_or("");
            let appearance = agent.get("appearance").and_then(Value::as_object);
            let color = appearance
                .and_then(|a| a.get("color"))
                .and_then(Value::as_str)
                .unwrap_or("cyan");
            let skills: Vec<Value> = agent
                .get("skills")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut b = Map::new();
            b.insert("key".into(), json!(key));
            b.insert("name".into(), json!(name));
            b.insert("color".into(), json!(color));
            b.insert("skills".into(), Value::Array(skills));
            if let Some(title) = agent.get("title").and_then(Value::as_str)
                && !title.is_empty()
            {
                b.insert("title".into(), json!(title));
            }
            if let Some(desc) = agent.get("description").and_then(Value::as_str)
                && !desc.is_empty()
            {
                b.insert("description".into(), json!(desc));
            }
            if let Some(soul) = agent.get("soul").and_then(Value::as_str)
                && !soul.is_empty()
            {
                b.insert("instructions".into(), json!(soul));
            }
            if let Some(av) = appearance
                .and_then(|a| a.get("avatar"))
                .and_then(Value::as_object)
                && let (Some(mime), Some(data)) = (
                    av.get("mime").and_then(Value::as_str),
                    av.get("data").and_then(Value::as_str),
                )
            {
                b.insert(
                    "picture".into(),
                    json!(format!("data:{mime};base64,{data}")),
                );
            }
            if leader == Some(key) {
                b.insert("lead".into(), Value::Bool(true));
            }
            Value::Object(b)
        })
        .collect();

    let skills: Vec<Value> = pkg
        .and_then(|p| p.get("skills"))
        .and_then(|s| s.get("entries"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|s| {
                    let sname = s.get("name").and_then(Value::as_str).unwrap_or("");
                    referenced.contains(sname) || agents.is_empty()
                })
                .map(|s| {
                    json!({
                        "name": s.get("name").and_then(Value::as_str).unwrap_or(""),
                        "description": s.get("description").and_then(Value::as_str).unwrap_or(""),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let routines: Vec<Value> = pkg
        .and_then(|p| p.get("routines"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|r| {
                    let akey = r.get("agent").and_then(Value::as_str).unwrap_or("");
                    json!({
                        "name": r.get("name").and_then(Value::as_str).unwrap_or(""),
                        "bot": names.get(akey).copied().unwrap_or(akey),
                        "prompt": r.get("prompt").and_then(Value::as_str).unwrap_or(""),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let mut apps: Vec<Value> = pkg
        .and_then(|p| p.get("requirements"))
        .and_then(|r| r.get("apps"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|a| {
                    json!({
                        "label": a.get("label").and_then(Value::as_str).unwrap_or(""),
                        "reason": a.get("reason").and_then(Value::as_str).unwrap_or(""),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(conns) = pkg
        .and_then(|p| p.get("connections"))
        .and_then(Value::as_array)
    {
        for c in conns {
            apps.push(json!({
                "label": c.get("label").and_then(Value::as_str).unwrap_or(""),
                "reason": c.get("reason").and_then(Value::as_str).unwrap_or(""),
            }));
        }
    }

    let group_chats: Vec<Value> = rooms
        .iter()
        .map(|r| {
            let members: Vec<Value> = r
                .get("members")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|k| Value::String(names.get(k).copied().unwrap_or(k).to_owned()))
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "name": r.get("name").and_then(Value::as_str).unwrap_or(""),
                "members": members,
            })
        })
        .collect();

    let mut out = Map::new();
    out.insert("scope".into(), json!(resolved_scope));
    out.insert(
        "name".into(),
        json!(
            pkg.and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
    );
    out.insert(
        "tagline".into(),
        json!(
            pkg.and_then(|p| p.get("tagline"))
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
    );
    out.insert(
        "summary".into(),
        json!(
            pkg.and_then(|p| p.get("summary"))
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
    );
    out.insert("bots".into(), Value::Array(bots));
    out.insert("skills".into(), Value::Array(skills));
    out.insert("routines".into(), Value::Array(routines));
    out.insert("apps".into(), Value::Array(apps));
    out.insert("groupChats".into(), Value::Array(group_chats));
    if let Some(brief) = pkg
        .and_then(|p| p.get("team"))
        .and_then(|t| t.get("brief"))
        .and_then(Value::as_str)
        && !trim(brief).is_empty()
    {
        out.insert("brief".into(), json!(brief));
    }
    Value::Object(out)
}

pub(super) fn manifest_details(value: &Value) -> Option<Value> {
    let root = value.as_object()?;
    if root.get("format").and_then(Value::as_str) != Some(TEAM_MANIFEST_FORMAT) {
        return None;
    }
    let team = root.get("team").and_then(Value::as_object)?;
    let name = team.get("name").and_then(Value::as_str)?;
    let mems = team.get("members").and_then(Value::as_array)?;
    if mems.is_empty() {
        return None;
    }
    let bots: Vec<Value> = mems
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            let mobj = m.as_object()?;
            let mname = trim(mobj.get("name").and_then(Value::as_str)?);
            if mname.is_empty() {
                return None;
            }
            let key = mobj
                .get("key")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| i.to_string());
            let color = mobj
                .get("appearance")
                .and_then(|a| a.get("color"))
                .and_then(Value::as_str)
                .unwrap_or("cyan");
            let mut b = Map::new();
            b.insert("key".into(), json!(key));
            b.insert("name".into(), json!(mname));
            b.insert("color".into(), json!(color));
            b.insert("skills".into(), json!([]));
            if let Some(t) = mobj.get("title").and_then(Value::as_str).map(trim)
                && !t.is_empty()
            {
                b.insert("title".into(), json!(t));
            }
            if let Some(d) = mobj.get("description").and_then(Value::as_str).map(trim)
                && !d.is_empty()
            {
                b.insert("description".into(), json!(d));
            }
            Some(Value::Object(b))
        })
        .collect();
    let description = team
        .get("description")
        .and_then(Value::as_str)
        .map(trim)
        .unwrap_or("");
    let mut out = Map::new();
    out.insert("scope".into(), json!("department"));
    out.insert("name".into(), json!(trim(name)));
    out.insert("tagline".into(), json!(description));
    if !description.is_empty() {
        out.insert("summary".into(), json!(description));
    }
    out.insert("bots".into(), Value::Array(bots));
    out.insert("skills".into(), json!([]));
    out.insert("routines".into(), json!([]));
    out.insert("apps".into(), json!([]));
    out.insert("groupChats".into(), json!([]));
    Some(Value::Object(out))
}

// ---- Team package export (`server/package-export.ts`, used by `ShareHost::build`) -----------

#[derive(Debug, Clone)]
pub(super) struct ExportableSkill {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) source: Option<String>,
    pub(super) license: Option<String>,
    pub(super) compatibility: Option<String>,
    pub(super) instructions: String,
    pub(super) enabled: bool,
    pub(super) files: Vec<(String, String)>,
}

impl ExportableSkill {
    fn same_content(&self, other: &Self) -> bool {
        self.instructions == other.instructions
            && self.description == other.description
            && self.source == other.source
            && self.license == other.license
            && self.compatibility == other.compatibility
            && self.files == other.files
    }
}

#[derive(Debug, Clone)]
pub(super) struct ExportSkip {
    pub(super) part: String,
    pub(super) reason: &'static str,
}

pub(super) struct TeamExportInput<'a> {
    pub(super) team: &'a str,
    pub(super) name: Option<&'a str>,
    pub(super) tagline: &'a str,
    pub(super) summary: &'a str,
    pub(super) author_name: &'a str,
    pub(super) bots: &'a [Obj],
    pub(super) routines: &'a [Value],
    pub(super) brief: Option<&'a str>,
    pub(super) skills_by_bot: &'a HashMap<String, Vec<ExportableSkill>>,
    pub(super) avatars: &'a HashMap<String, String>,
    pub(super) skipped: Vec<ExportSkip>,
}

pub(super) struct TeamExportResult {
    pub(super) document: Value,
    pub(super) redacted: Vec<String>,
    pub(super) skipped: Vec<ExportSkip>,
    pub(super) bot_keys: HashMap<String, String>,
}

fn parse_data_url_picture(value: &str) -> Result<(&'static str, String), &'static str> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^data:(image/(?:png|jpeg|webp));base64,([A-Za-z0-9+/]+={0,2})$")
            .expect("data url")
    });
    let Some(caps) = re.captures(value) else {
        return Err("picture_invalid");
    };
    let mime = match &caps[1] {
        "image/png" => "image/png",
        "image/jpeg" => "image/jpeg",
        "image/webp" => "image/webp",
        _ => return Err("picture_invalid"),
    };
    let data = &caps[2];
    let Some(bytes) = decode_base64_js(data) else {
        return Err("picture_invalid");
    };
    if bytes.len() > AVATAR_MAX_BYTES {
        return Err("picture_too_large");
    }
    if !picture_matches_mime(&bytes, mime) {
        return Err("picture_invalid");
    }
    Ok((mime, data.to_owned()))
}

pub(super) fn create_team_package_export(
    input: TeamExportInput<'_>,
) -> Result<TeamExportResult, String> {
    let team = trim(input.team);
    let bots: Vec<&Obj> = input
        .bots
        .iter()
        .filter(|b| !truthy(b.get("hidden")) && trim(get_str(b, "section").unwrap_or("")) == team)
        .collect();
    if bots.is_empty() {
        return Err("Add a bot to this department before sharing it.".to_owned());
    }
    let mut skipped = input.skipped;
    let display_name = input
        .name
        .map(trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (!team.is_empty()).then_some(team))
        .unwrap_or("General");

    let installed_ids: HashSet<Option<&str>> = bots
        .iter()
        .map(|b| {
            b.get("installedPackage")
                .and_then(|p| p.get("id"))
                .and_then(Value::as_str)
        })
        .collect();
    let inherited = if installed_ids.len() == 1 {
        installed_ids.into_iter().next().flatten()
    } else {
        None
    };
    let package_id = inherited
        .map(str::to_owned)
        .unwrap_or_else(|| slug_of(if !team.is_empty() { team } else { display_name }, "team"));

    // Stable bot keys
    let mut used_bot_keys = HashSet::new();
    let mut bot_keys: HashMap<String, String> = HashMap::new();
    for bot in &bots {
        let id = get_str(bot, "id").unwrap_or("");
        if let Some(pkg) = bot.get("installedPackage")
            && pkg.get("id").and_then(Value::as_str) == Some(package_id.as_str())
            && let Some(ak) = pkg.get("agentKey").and_then(Value::as_str)
            && is_key_str(ak)
            && used_bot_keys.insert(ak.to_owned())
        {
            bot_keys.insert(id.to_owned(), ak.to_owned());
        }
    }
    for (idx, bot) in bots.iter().enumerate() {
        let id = get_str(bot, "id").unwrap_or("");
        if !bot_keys.contains_key(id) {
            let name = get_str(bot, "name").unwrap_or("");
            let k = portable_key(name, &format!("bot-{}", idx + 1), &mut used_bot_keys);
            bot_keys.insert(id.to_owned(), k);
        }
    }

    // Playbooks
    let mut playbooks: Vec<Value> = Vec::new();
    let mut pb_keys = HashSet::new();
    let mut agent_playbooks: HashMap<String, Vec<String>> = HashMap::new();
    for bot in &bots {
        let bid = get_str(bot, "id").unwrap_or("");
        let akey = &bot_keys[bid];
        let mut assigned = Vec::new();
        if let Some(pbs) = bot.get("playbooks").and_then(Value::as_array) {
            for pb in pbs {
                let Some(pobj) = pb.as_object() else {
                    continue;
                };
                let orig_key = get_str(pobj, "key").unwrap_or("");
                let existing = playbooks
                    .iter()
                    .find(|c| c.get("key").and_then(Value::as_str) == Some(orig_key));
                let same = existing.is_some_and(|e| {
                    e.get("name") == pobj.get("name")
                        && e.get("summary") == pobj.get("summary")
                        && e.get("instructions") == pobj.get("instructions")
                        && e.get("triggers") == pobj.get("triggers")
                });
                if let Some(e) = existing
                    && same
                {
                    assigned.push(
                        e.get("key")
                            .and_then(Value::as_str)
                            .unwrap_or(orig_key)
                            .to_owned(),
                    );
                    continue;
                }
                let raw_key = if existing.is_some() {
                    format!("{akey}-{orig_key}")
                } else {
                    orig_key.to_owned()
                };
                let k = portable_key(&raw_key, &format!("{akey}-playbook"), &mut pb_keys);
                if !playbooks
                    .iter()
                    .any(|c| c.get("key").and_then(Value::as_str) == Some(k.as_str()))
                {
                    let mut entry = pobj.clone();
                    entry.insert("key".into(), json!(k));
                    playbooks.push(Value::Object(entry));
                }
                assigned.push(k);
            }
        }
        agent_playbooks.insert(bid.to_owned(), assigned);
    }

    // fitSkills (skillSelection: "all")
    let mut first_by_name: HashMap<String, &ExportableSkill> = HashMap::new();
    let mut conflicted = HashSet::new();
    for bot in &bots {
        let bid = get_str(bot, "id").unwrap_or("");
        for sk in input
            .skills_by_bot
            .get(bid)
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            if let Some(first) = first_by_name.get(&sk.name) {
                if !first.same_content(sk) {
                    conflicted.insert(sk.name.clone());
                }
            } else {
                first_by_name.insert(sk.name.clone(), sk);
            }
        }
    }
    let mut conflicted_sorted: Vec<String> = conflicted.iter().cloned().collect();
    conflicted_sorted.sort();
    for name in &conflicted_sorted {
        skipped.push(ExportSkip {
            part: format!("skills[{name}]"),
            reason: "skill_conflict",
        });
    }
    let mut fitted: HashMap<String, Vec<&ExportableSkill>> = HashMap::new();
    for bot in &bots {
        let bid = get_str(bot, "id").unwrap_or("");
        let own: Vec<&ExportableSkill> = input
            .skills_by_bot
            .get(bid)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter(|s| !conflicted.contains(&s.name))
            .collect();
        let mut ranked = own.clone();
        ranked.sort_by(|a, b| b.enabled.cmp(&a.enabled).then_with(|| a.name.cmp(&b.name)));
        for sk in ranked.iter().skip(AGENT_MAX_SKILLS) {
            skipped.push(ExportSkip {
                part: format!("agents[{}].skills[{}]", bot_keys[bid], sk.name),
                reason: "bot_skill_limit",
            });
        }
        let kept: HashSet<&str> = ranked
            .iter()
            .take(AGENT_MAX_SKILLS)
            .map(|s| s.name.as_str())
            .collect();
        fitted.insert(
            bid.to_owned(),
            own.into_iter()
                .filter(|s| kept.contains(s.name.as_str()))
                .collect(),
        );
    }
    let mut skill_names_on: HashMap<String, bool> = HashMap::new();
    for list in fitted.values() {
        for sk in list {
            let entry = skill_names_on.entry(sk.name.clone()).or_insert(false);
            if sk.enabled {
                *entry = true;
            }
        }
    }
    if skill_names_on.len() > PACKAGE_MAX_SKILLS {
        let mut ranked: Vec<(String, bool)> = skill_names_on.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let left: HashSet<String> = ranked
            .into_iter()
            .skip(PACKAGE_MAX_SKILLS)
            .map(|(n, _)| n)
            .collect();
        let mut left_sorted: Vec<String> = left.iter().cloned().collect();
        left_sorted.sort();
        for name in &left_sorted {
            skipped.push(ExportSkip {
                part: format!("skills[{name}]"),
                reason: "team_skill_limit",
            });
        }
        for list in fitted.values_mut() {
            list.retain(|s| !left.contains(&s.name));
        }
    }

    let mut pkg_skills_order: Vec<String> = Vec::new();
    let mut pkg_skills_map: HashMap<String, &ExportableSkill> = HashMap::new();
    let mut agent_skills: HashMap<String, Vec<String>> = HashMap::new();
    for bot in &bots {
        let bid = get_str(bot, "id").unwrap_or("");
        let mut assigned = Vec::new();
        for sk in fitted.get(bid).map(Vec::as_slice).unwrap_or(&[]) {
            if !pkg_skills_map.contains_key(&sk.name) {
                pkg_skills_order.push(sk.name.clone());
                pkg_skills_map.insert(sk.name.clone(), sk);
            }
            if !assigned.contains(&sk.name) {
                assigned.push(sk.name.clone());
            }
        }
        agent_skills.insert(bid.to_owned(), assigned);
    }

    // Required apps from installedPackage
    let mut req_apps_order: Vec<String> = Vec::new();
    let mut req_apps_map: HashMap<String, Value> = HashMap::new();
    for bot in &bots {
        if let Some(arr) = bot
            .get("installedPackage")
            .and_then(|p| p.get("requiredApps"))
            .and_then(Value::as_array)
        {
            for app in arr {
                let Some(slug) = app.get("slug").and_then(Value::as_str) else {
                    continue;
                };
                match req_apps_map.get(slug) {
                    None => {
                        req_apps_order.push(slug.to_owned());
                        req_apps_map.insert(slug.to_owned(), app.clone());
                    }
                    Some(existing)
                        if existing.get("optional").and_then(Value::as_bool) == Some(true)
                            && app.get("optional").and_then(Value::as_bool) != Some(true) =>
                    {
                        req_apps_map.insert(slug.to_owned(), app.clone());
                    }
                    _ => {}
                }
            }
        }
    }
    let req_apps: Vec<Value> = req_apps_order
        .into_iter()
        .filter_map(|s| req_apps_map.remove(&s))
        .collect();

    // Agents
    let mut agents = Vec::with_capacity(bots.len());
    for bot in &bots {
        let bid = get_str(bot, "id").unwrap_or("");
        let akey = &bot_keys[bid];
        let mut appearance = Map::new();
        appearance.insert(
            "color".into(),
            json!(get_str(bot, "color").unwrap_or("cyan")),
        );
        if let Some(expr) = get_str(bot, "mascotExpression").filter(|s| !s.is_empty()) {
            appearance.insert("mascotExpression".into(), json!(expr));
        }
        if let Some(body) = get_str(bot, "mascotBody").filter(|s| !s.is_empty()) {
            appearance.insert("mascotBody".into(), json!(body));
        }
        if let Some(data_url) = input.avatars.get(bid) {
            let crop = match get_str(bot, "avatarCrop") {
                Some("rounded") => "rounded",
                Some("square") => "square",
                _ => "circle",
            };
            match parse_data_url_picture(data_url) {
                Ok((mime, data)) => {
                    appearance.insert(
                        "avatar".into(),
                        json!({ "mime": mime, "data": data, "crop": crop }),
                    );
                }
                Err(reason) => {
                    skipped.push(ExportSkip {
                        part: format!("agents[{akey}].appearance.avatar"),
                        reason,
                    });
                }
            }
        }
        let mut agent = Map::new();
        agent.insert("key".into(), json!(akey));
        agent.insert("name".into(), json!(get_str(bot, "name").unwrap_or("")));
        if let Some(t) = get_str(bot, "title").filter(|s| !s.is_empty()) {
            agent.insert("title".into(), json!(t));
        }
        if let Some(d) = get_str(bot, "description").filter(|s| !s.is_empty()) {
            agent.insert("description".into(), json!(d));
        }
        if let Some(s) = get_str(bot, "soul").filter(|s| !s.is_empty()) {
            agent.insert("soul".into(), json!(s));
        }
        agent.insert("appearance".into(), Value::Object(appearance));
        if bot.get("recordBrowserSteps").and_then(Value::as_bool) == Some(true) {
            agent.insert("recordBrowserSteps".into(), Value::Bool(true));
        }
        if let Some(pbs) = agent_playbooks.get(bid)
            && !pbs.is_empty()
        {
            agent.insert("playbooks".into(), json!(pbs));
        }
        if let Some(sks) = agent_skills.get(bid)
            && !sks.is_empty()
        {
            agent.insert("skills".into(), json!(sks));
        }
        agents.push(Value::Object(agent));
    }

    // Routines (only non-limit_reset, non-room-goal since Rust owns empty groups)
    let mut used_routine_keys = HashSet::new();
    let mut routines_out = Vec::new();
    for (idx, r) in input.routines.iter().enumerate() {
        let Some(robj) = r.as_object() else {
            continue;
        };
        let bid = get_str(robj, "botId").unwrap_or("");
        if !bot_keys.contains_key(bid) {
            continue;
        }
        if get_str(robj, "target") == Some("room-goal") {
            continue;
        }
        let sched = robj.get("schedule");
        if sched.and_then(|s| s.get("type")).and_then(Value::as_str) == Some("limit_reset") {
            continue;
        }
        let rname = get_str(robj, "name").unwrap_or("");
        let rkey = portable_key(
            rname,
            &format!("routine-{}", idx + 1),
            &mut used_routine_keys,
        );
        if robj
            .get("attachments")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            skipped.push(ExportSkip {
                part: format!("routines[{rkey}].attachments"),
                reason: "files_not_shared",
            });
        }
        let mut rout = Map::new();
        rout.insert("key".into(), json!(rkey));
        rout.insert("name".into(), json!(rname));
        rout.insert("agent".into(), json!(bot_keys[bid]));
        rout.insert(
            "prompt".into(),
            json!(get_str(robj, "prompt").unwrap_or("")),
        );
        rout.insert(
            "runOn".into(),
            json!(get_str(robj, "runOn").unwrap_or("maus")),
        );
        if let Some(s) = sched {
            rout.insert("schedule".into(), s.clone());
        }
        if let Some(d) = robj.get("durationMinutes") {
            rout.insert("durationMinutes".into(), d.clone());
        }
        if let Some(t) = robj.get("timeoutMinutes") {
            rout.insert("timeoutMinutes".into(), t.clone());
        }
        if get_str(robj, "overlap") == Some("queue") {
            rout.insert("overlap".into(), json!("queue"));
        }
        if robj.get("continuity").and_then(Value::as_bool) == Some(true) {
            rout.insert("continuity".into(), Value::Bool(true));
        }
        if robj.get("runOnStartup").and_then(Value::as_bool) == Some(true) {
            rout.insert("runOnStartup".into(), Value::Bool(true));
        }
        rout.insert(
            "enabledAfterInstall".into(),
            Value::Bool(
                robj.get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
        );
        routines_out.push(Value::Object(rout));
    }

    let chief_key = bots
        .iter()
        .find(|b| truthy(b.get("chiefOfStaff")))
        .and_then(|b| get_str(b, "id"))
        .and_then(|id| bot_keys.get(id))
        .cloned();
    let brief = input.brief.filter(|b| !trim(b).is_empty());

    let mut team_obj = Map::new();
    let team_label = if !team.is_empty() { team } else { display_name };
    team_obj.insert("name".into(), json!(trim(&slice_utf16(team_label, 0, 60))));
    if let Some(b) = brief {
        team_obj.insert("brief".into(), json!(b));
    }
    if let Some(l) = chief_key {
        team_obj.insert("leader".into(), json!(l));
    }

    let setup_minutes = (bots.len() + req_apps.len() * 2).clamp(2, 240);
    let mut def = Map::new();
    def.insert("id".into(), json!(package_id));
    def.insert("release".into(), json!("1.0.0"));
    def.insert("name".into(), json!(display_name));
    def.insert("tagline".into(), json!(input.tagline));
    def.insert("summary".into(), json!(input.summary));
    def.insert("category".into(), json!("Community"));
    def.insert("author".into(), json!({ "name": input.author_name }));
    def.insert("license".into(), json!("Unspecified"));
    def.insert(
        "outcomes".into(),
        json!(["Recreate this team without copying chat history or private settings."]),
    );
    def.insert("setupMinutes".into(), json!(setup_minutes));
    def.insert(
        "requirements".into(),
        json!({ "apps": req_apps, "capabilities": [] }),
    );
    def.insert("team".into(), Value::Object(team_obj));
    def.insert("agents".into(), Value::Array(agents));
    if !routines_out.is_empty() {
        def.insert("routines".into(), Value::Array(routines_out));
    }
    if !playbooks.is_empty() {
        def.insert("playbooks".into(), Value::Array(playbooks));
    }
    if !pkg_skills_order.is_empty() {
        let entries: Vec<Value> = pkg_skills_order
            .into_iter()
            .filter_map(|name| {
                let sk = pkg_skills_map.get(&name)?;
                let mut m = Map::new();
                m.insert("name".into(), json!(sk.name));
                m.insert("description".into(), json!(sk.description));
                if let Some(ref s) = sk.source {
                    m.insert("source".into(), json!(s));
                }
                if let Some(ref l) = sk.license {
                    m.insert("license".into(), json!(l));
                }
                if let Some(ref c) = sk.compatibility {
                    m.insert("compatibility".into(), json!(c));
                }
                m.insert("instructions".into(), json!(sk.instructions));
                if !sk.files.is_empty() {
                    let fs: Vec<Value> = sk
                        .files
                        .iter()
                        .map(|(p, c)| json!({ "path": p, "content": c }))
                        .collect();
                    m.insert("files".into(), Value::Array(fs));
                }
                Some(Value::Object(m))
            })
            .collect();
        def.insert("skills".into(), json!({ "version": 1, "entries": entries }));
    }

    let ver = package_version_for(&def);
    let raw_doc = json!({
        "format": PACKAGE_FORMAT,
        "version": ver,
        "package": Value::Object(def),
    });
    let (redacted_doc, redacted) = redact_package_secrets(&raw_doc);
    let validated = parse_package_document(&redacted_doc, true).map_err(|e| {
        if e.code == PackageErrorCode::TooLarge {
            "This department is too large to share (4 MB). Leave out pictures, starter notes or some skills and try again.".to_owned()
        } else {
            e.message
        }
    })?;

    Ok(TeamExportResult {
        document: validated,
        redacted,
        skipped,
        bot_keys,
    })
}
