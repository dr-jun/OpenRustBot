//! Port of `shared/redact.ts` (`redactSecretsInText`) and `server/message-redaction.ts`
//! (`redactBotAuthored`): bot-authored text is scrubbed of secrets before it is stored or sent.
//!
//! JavaScript's `\b` is an ASCII word boundary. Every `\b` here sits beside a word character, so it is
//! written as the equivalent look-around on `[A-Za-z0-9_]`, which stays ASCII whatever the engine's
//! Unicode mode. Its `\s` is its own set of white space ([`WS`]), not this engine's, and its `\d` is
//! `[0-9]`. Saved website passwords ("held secrets") are scrubbed by value in the original;
//! nothing holds one yet in this build (the Vault is Slice 4).

use std::sync::OnceLock;

use fancy_regex::{Captures, Regex};
use serde_json::Value;

use crate::js::{Obj, WS, get_str, utf16_len};

const B: &str = "(?<![A-Za-z0-9_])";

fn compile(pattern: &str) -> Regex {
    // INFALLIBLE: every pattern is a constant checked by the tests below.
    Regex::new(pattern).expect("constant redaction pattern")
}

fn compile_linear(pattern: &str) -> regex::Regex {
    // INFALLIBLE: every pattern is a constant checked by the tests below.
    regex::Regex::new(pattern).expect("constant linear redaction pattern")
}

fn marker() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| compile_linear(r"^«redacted [0-9]+ chars»$"))
}

/// What a secret becomes: its length stays, and masking a mask changes nothing.
pub fn mask(value: &str) -> String {
    if marker().is_match(value) {
        value.to_owned()
    } else {
        format!("«redacted {} chars»", utf16_len(value))
    }
}

#[derive(Clone, Copy)]
enum TrailBoundary {
    None,
    NotRun,
    NotWord,
}

struct PrefixPattern {
    re: regex::Regex,
    trail: TrailBoundary,
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_basic_after_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

fn key_prefix_prefilter() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile_linear(
            r"(?-u)om[dg]_|sk-|sk_|rk_|xai-|gsk_|csk-|LLM\||hf_|pypi-AgE|gh[pousr]_|github_pat_|gl(?:pat|dt|rtr?)-|xox[abposr]-|xapp-|AKIA|ASIA|AIza|npm_|ntn_|pplx-|whsec_|SG\.|bak_",
        )
    })
}

fn key_prefixes() -> &'static [PrefixPattern] {
    static RES: OnceLock<Vec<PrefixPattern>> = OnceLock::new();
    RES.get_or_init(|| {
        [
            (r"om[dg]_[A-Za-z0-9_-]{43}", TrailBoundary::NotRun),
            (
                r"sk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_-]{16,}",
                TrailBoundary::None,
            ),
            (
                r"(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}",
                TrailBoundary::None,
            ),
            (r"xai-[A-Za-z0-9_-]{20,}", TrailBoundary::None),
            (r"gsk_[A-Za-z0-9]{40,}", TrailBoundary::None),
            (r"csk-[A-Za-z0-9]{32,}", TrailBoundary::None),
            (r"LLM\|\d{6,}\|[A-Za-z0-9_-]{16,}", TrailBoundary::None),
            (r"hf_[A-Za-z0-9]{30,}", TrailBoundary::None),
            (r"pypi-AgE[A-Za-z0-9_-]{82,}", TrailBoundary::None),
            (
                r"(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}",
                TrailBoundary::None,
            ),
            (r"github_pat_[A-Za-z0-9_]{20,}", TrailBoundary::None),
            (
                r"gl(?:pat|dt|rtr?)-[A-Za-z0-9_-]{20,}(?:\.[A-Za-z0-9_-]+)*",
                TrailBoundary::None,
            ),
            (r"xox[abposr]-[A-Za-z0-9-]{20,}", TrailBoundary::None),
            (r"xapp-\d-[A-Za-z0-9-]{20,}", TrailBoundary::None),
            (r"(?:AKIA|ASIA)[0-9A-Z]{16}", TrailBoundary::NotWord),
            (r"AIza[0-9A-Za-z_-]{30,}", TrailBoundary::None),
            (r"npm_[A-Za-z0-9]{20,}", TrailBoundary::None),
            (r"ntn_[A-Za-z0-9]{46}", TrailBoundary::NotRun),
            (r"pplx-[A-Za-z0-9]{48}", TrailBoundary::NotRun),
            (r"whsec_[A-Za-z0-9_-]{20,}", TrailBoundary::None),
            (
                r"SG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}",
                TrailBoundary::NotRun,
            ),
            (r"bak_[A-Za-z0-9_-]{20,}", TrailBoundary::None),
        ]
        .iter()
        .map(|(body, trail)| PrefixPattern {
            re: compile_linear(&format!("(?-u){body}")),
            trail: *trail,
        })
        .collect()
    })
}

fn replace_checked(
    text: String,
    re: &regex::Regex,
    check: impl Fn(&[u8], usize, usize) -> bool,
    with: impl Fn(&regex::Captures<'_>) -> String,
) -> String {
    let bytes = text.as_bytes();
    let mut scan = 0usize;
    let mut last = 0usize;
    let mut out: Option<String> = None;
    while scan <= bytes.len() {
        let Some(caps) = re.captures_at(&text, scan) else {
            break;
        };
        let Some(m) = caps.get(0) else {
            break;
        };
        if check(bytes, m.start(), m.end()) {
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
            buf.push_str(&text[last..m.start()]);
            buf.push_str(&with(&caps));
            last = m.end();
            scan = m.end().max(m.start() + 1);
        } else {
            let step = text[m.start()..].chars().next().map_or(1, char::len_utf8);
            scan = m.start() + step;
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[last..]);
            buf
        }
        None => text,
    }
}

fn group<'a>(caps: &'a Captures<'_>, index: usize) -> &'a str {
    caps.get(index).map_or("", |m| m.as_str())
}

fn linear_group<'a>(caps: &'a regex::Captures<'_>, index: usize) -> &'a str {
    caps.get(index).map_or("", |m| m.as_str())
}

fn quoted_value<'a>(
    caps: &'a regex::Captures<'_>,
    dq: usize,
    sq: usize,
    bare: usize,
) -> (&'static str, &'a str) {
    if let Some(m) = caps.get(dq) {
        ("\"", m.as_str())
    } else if let Some(m) = caps.get(sq) {
        ("'", m.as_str())
    } else {
        ("", caps.get(bare).map_or("", |m| m.as_str()))
    }
}

fn is_run(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn run_end(bytes: &[u8], mut from: usize) -> usize {
    while from < bytes.len() && is_run(bytes[from]) {
        from += 1;
    }
    from
}

/// Each JWT as `[start, end)` byte offsets, by a linear scan (`jwtSpans`).
fn jwt_spans(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut from = 0;
    while let Some(found) = text.get(from..).and_then(|rest| rest.find("eyJ")) {
        let at = from + found;
        if at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_') {
            from = at + 1;
            continue;
        }
        let first = run_end(bytes, at);
        if first - at - 3 < 8 || bytes.get(first) != Some(&b'.') {
            from = first.max(at + 1);
            continue;
        }
        let second = run_end(bytes, first + 1);
        if second - first - 1 < 8 || bytes.get(second) != Some(&b'.') {
            from = first;
            continue;
        }
        let mut third = run_end(bytes, second + 1);
        while third > second + 1 && bytes[third - 1] == b'-' {
            third -= 1;
        }
        if third - second - 1 < 8 {
            from = first;
            continue;
        }
        spans.push((at, third));
        from = third;
    }
    spans
}

fn mask_jwts(text: String) -> String {
    let spans = jwt_spans(&text);
    if spans.is_empty() {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (start, end) in spans {
        out.push_str(&text[last..start]);
        out.push_str(&mask(&text[start..end]));
        last = end;
    }
    out.push_str(&text[last..]);
    out
}

fn mask_pem_blocks(text: String) -> String {
    static BEGIN: OnceLock<regex::Regex> = OnceLock::new();
    static END: OnceLock<regex::Regex> = OnceLock::new();
    // INFALLIBLE: constant patterns.
    let begin = BEGIN.get_or_init(|| {
        regex::Regex::new("-----BEGIN [A-Z ]*PRIVATE KEY-----").expect("pem begin")
    });
    let end =
        END.get_or_init(|| regex::Regex::new("-----END [A-Z ]*PRIVATE KEY-----").expect("pem end"));
    let mut out = String::new();
    let mut last = 0;
    let mut at = 0;
    while let Some(opened) = begin.find_at(&text, at) {
        let Some(closed) = end.find_at(&text, opened.end()) else {
            break;
        };
        out.push_str(&text[last..opened.start()]);
        out.push_str(opened.as_str());
        out.push('\n');
        out.push_str(&mask(crate::js::trim(&text[opened.end()..closed.start()])));
        out.push('\n');
        out.push_str(closed.as_str());
        last = closed.end();
        at = last;
    }
    if last == 0 {
        return text;
    }
    out.push_str(&text[last..]);
    out
}

struct Shapes {
    bearer: regex::Regex,
    basic_auth: regex::Regex,
    key_value: regex::Regex,
    key_suffix: regex::Regex,
    secret_flag: regex::Regex,
    url_userinfo: regex::Regex,
}

fn shapes() -> &'static Shapes {
    static SHAPES: OnceLock<Shapes> = OnceLock::new();
    SHAPES.get_or_init(|| Shapes {
        bearer: compile_linear(&format!(
            r"(Bearer[{WS}]+)((?-u:[A-Za-z0-9._~+/=-]{{12,}}))"
        )),
        basic_auth: compile_linear(&format!(
            r#"((?i-u:Authorization)["']?[{WS}]*[:=][{WS}]*["']?(?i-u:Basic)[{WS}]+)((?-u:[A-Za-z0-9+/]{{4,}}={{0,2}}))"#
        )),
        key_value: compile_linear(&format!(
            r#"((?i-u:(?:api[_-]?key|apikey|secret|token|password|passwd|authorization|auth[_-]?token|access[_-]?key|private[_-]?key)s?))(["']?[{WS}]*[=:][{WS}]*)(?:"((?-u:[A-Za-z0-9._~+/=-]{{8,}}))"|'((?-u:[A-Za-z0-9._~+/=-]{{8,}}))'|((?-u:[A-Za-z0-9._~+/=-]{{8,}})))"#
        )),
        key_suffix: compile_linear(
            r#"(?i-u:([_-]key)s?(=)(?:"([A-Za-z0-9._~+/=-]+)"|'([A-Za-z0-9._~+/=-]+)'|([A-Za-z0-9._~+/=-]+)))"#,
        ),
        secret_flag: compile_linear(&format!(
            r#"((?i-u:--(?:token|password|passwd|api-key|apikey|secret|access-key|auth-token))(?:=|[{WS}]+))(?:"((?-u:[A-Za-z0-9._~+/=][A-Za-z0-9._~+/=-]*))"|'((?-u:[A-Za-z0-9._~+/=][A-Za-z0-9._~+/=-]*))'|((?-u:[A-Za-z0-9._~+/=][A-Za-z0-9._~+/=-]*)))"#
        )),
        url_userinfo: compile_linear(&format!(
            r#"((?i-u:[a-z][a-z0-9+.-]{{0,31}})://[^{WS}/:@'"]+:)([^{WS}/@'"«»]+)(@)"#
        )),
    })
}

/// `holdsCredential` (`shared/redact.ts:96-98`): whether `text` contains a private-key PEM block,
/// a known provider/token key prefix, or a JWT.
pub fn holds_credential(text: &str) -> bool {
    if mask_pem_blocks(text.to_owned()) != text {
        return true;
    }
    if key_prefix_prefilter().is_match(text) {
        let bytes = text.as_bytes();
        for pat in key_prefixes() {
            for m in pat.re.find_iter(text) {
                let start = m.start();
                let end = m.end();
                let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
                let after_ok = match pat.trail {
                    TrailBoundary::None => true,
                    TrailBoundary::NotRun => end == bytes.len() || !is_run(bytes[end]),
                    TrailBoundary::NotWord => end == bytes.len() || !is_word_byte(bytes[end]),
                };
                if before_ok && after_ok {
                    return true;
                }
            }
        }
    }
    !jwt_spans(text).is_empty()
}

/// `redactSecretsInText`.
pub fn redact_secrets_in_text(text: &str) -> String {
    if utf16_len(text) < 8 {
        return text.to_owned();
    }
    let mut out = mask_pem_blocks(text.to_owned());
    if key_prefix_prefilter().is_match(&out) {
        for pat in key_prefixes() {
            out = replace_checked(
                out,
                &pat.re,
                |bytes, start, end| {
                    let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
                    let after_ok = match pat.trail {
                        TrailBoundary::None => true,
                        TrailBoundary::NotRun => end == bytes.len() || !is_run(bytes[end]),
                        TrailBoundary::NotWord => end == bytes.len() || !is_word_byte(bytes[end]),
                    };
                    before_ok && after_ok
                },
                |caps| mask(linear_group(caps, 0)),
            );
        }
    }
    out = mask_jwts(out);
    let shapes = shapes();
    if out.contains("Bearer") {
        out = replace_checked(
            out,
            &shapes.bearer,
            |bytes, start, _| start == 0 || !is_word_byte(bytes[start - 1]),
            |c| format!("{}{}", linear_group(c, 1), mask(linear_group(c, 2))),
        );
    }
    out = replace_checked(
        out,
        &shapes.basic_auth,
        |bytes, start, end| {
            (start == 0 || !is_word_byte(bytes[start - 1]))
                && (end == bytes.len() || !is_basic_after_byte(bytes[end]))
        },
        |c| format!("{}{}", linear_group(c, 1), mask(linear_group(c, 2))),
    );
    let assignment = |c: &regex::Captures<'_>| {
        let (quote, val) = quoted_value(c, 3, 4, 5);
        format!(
            "{}{}{}{}{}",
            linear_group(c, 1),
            linear_group(c, 2),
            quote,
            mask(val),
            quote
        )
    };
    if out.as_bytes().iter().any(|&b| b == b'=' || b == b':') {
        out = replace_checked(
            out,
            &shapes.key_value,
            |bytes, start, _| start == 0 || !bytes[start - 1].is_ascii_alphanumeric(),
            assignment,
        );
    }
    if out.contains('=') {
        out = replace_checked(
            out,
            &shapes.key_suffix,
            |bytes, start, _| start > 0 && is_run(bytes[start - 1]),
            assignment,
        );
    }
    if out.contains("--") {
        out = shapes
            .secret_flag
            .replace_all(&out, |c: &regex::Captures<'_>| {
                let (quote, val) = quoted_value(c, 2, 3, 4);
                format!("{}{}{}{}", linear_group(c, 1), quote, mask(val), quote)
            })
            .into_owned();
    }
    if out.contains("://") && out.contains('@') {
        out = shapes
            .url_userinfo
            .replace_all(&out, |c: &regex::Captures<'_>| {
                format!(
                    "{}{}{}",
                    linear_group(c, 1),
                    mask(linear_group(c, 2)),
                    linear_group(c, 3)
                )
            })
            .into_owned();
    }
    out
}

/// `redactBotAuthored` for the fields this build writes: a bot line's text and its tool chip's name and summary.
/// What the person typed stays as typed.
pub fn redact_bot_authored(mut message: Obj) -> Obj {
    if get_str(&message, "role") != Some("bot") {
        return message;
    }
    if let Some(text) = get_str(&message, "text").map(redact_secrets_in_text) {
        message.insert("text".into(), Value::String(text));
    }
    if let Some(Value::Object(tool)) = message.get_mut("tool")
        && tool
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| !name.is_empty())
    {
        for key in ["name", "summary"] {
            if let Some(clean) = tool
                .get(key)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(redact_secrets_in_text)
            {
                tool.insert(key.into(), Value::String(clean));
            }
        }
    }
    message
}

// ---- Admin-activity value redaction (`server/admin-activity.ts:80-160`) ----

/// Name parts that mark a credential (case-insensitive substring), plus `key` alone or as a suffix
/// (`apiKey`, `xai_key`). Mirrors `SECRET_PARTS` in `server/admin-activity.ts:81`.
const AUDIT_SECRET_PARTS: [&str; 11] = [
    "token",
    "secret",
    "password",
    "passwd",
    "passphrase",
    "credential",
    "authorization",
    "cookie",
    "bearer",
    "apikey",
    "api_key",
];
const AUDIT_MAX_VALUE_CHARS: usize = 2_000;
const AUDIT_HIDDEN: &str = "[hidden]";

fn is_opaque_map(name: &str) -> bool {
    name.eq_ignore_ascii_case("headers")
        || name.eq_ignore_ascii_case("env")
        || name.eq_ignore_ascii_case("environment")
}

/// `isSecretName` (`server/admin-activity.ts:87-93`).
fn is_audit_secret_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    // Counts, not credentials: `maxTokens`, `contextTokens`.
    if lower.ends_with("tokens") {
        return false;
    }
    if AUDIT_SECRET_PARTS.iter().any(|part| lower.contains(part)) {
        return true;
    }
    let key_suffix_lower = lower
        .strip_suffix("keys")
        .or_else(|| lower.strip_suffix("key"))
        .is_some_and(|prefix| {
            prefix.is_empty()
                || prefix.ends_with('_')
                || prefix.ends_with('.')
                || prefix.ends_with('-')
        });
    let camel_key_suffix = name
        .strip_suffix("Keys")
        .or_else(|| name.strip_suffix("Key"))
        .is_some_and(|prefix| prefix.as_bytes().last().is_some_and(u8::is_ascii_lowercase));
    key_suffix_lower || camel_key_suffix
}

/// `isSecretParameter` (`server/admin-activity.ts:97-102`): a CLI flag or URL parameter naming a
/// credential (`-k`, `--api-key`, `--token=…`, `?key=`, `&access_token=`, `?sig=`).
fn is_audit_secret_parameter(name: &str) -> bool {
    if name == "-k" || name == "-K" {
        return true;
    }
    let bare = name.trim_start_matches('-');
    is_audit_secret_name(bare)
        || matches!(
            bare.to_ascii_lowercase().as_str(),
            "auth" | "sig" | "signature" | "pass" | "pwd" | "code"
        )
}

/// `keyLikeSegment` (`server/admin-activity.ts:105-107`): a run of 16+ mixed ASCII letters and
/// digits; a slug or UUID is not.
fn key_like_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let start = i;
        let mut has_digit = false;
        let mut has_alpha = false;
        while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
            has_digit |= bytes[i].is_ascii_digit();
            has_alpha |= bytes[i].is_ascii_alphabetic();
            i += 1;
        }
        if i - start >= 16 && has_digit && has_alpha {
            return true;
        }
    }
    false
}

struct AuditPatterns {
    url: Regex,
    url_param: regex::Regex,
    flag_only: regex::Regex,
    flag_inline: regex::Regex,
}

fn audit_patterns() -> &'static AuditPatterns {
    static PATTERNS: OnceLock<AuditPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| AuditPatterns {
        // The original's `i` folds ASCII only (no `u` flag): the scheme's first letter is written in both cases.
        url: compile(&format!(
            r"{B}([A-Za-z][A-Za-z0-9_+.-]*://)([^{WS}/?#]*)([^{WS}?#]*)([^{WS}]*)"
        )),
        // INFALLIBLE: constant regex patterns verified by unit tests.
        url_param: regex::Regex::new(&format!(r"([?&;#])([^=&#{WS}]+)=([^&#{WS}]+)"))
            .expect("url param regex"),
        flag_only: regex::Regex::new(r"^--?[A-Za-z0-9_-]+$").expect("flag only regex"),
        flag_inline: regex::Regex::new(r"^(--?[A-Za-z0-9_-]+)=([^\r\n\u{2028}\u{2029}]+)$")
            .expect("flag inline regex"),
    })
}

/// `maskUrlSecrets` (`server/admin-activity.ts:110-118`): credentials before the host
/// (`user:pass@`, `TOKEN@`), key-like path segments, and credential-named query or fragment values.
pub fn mask_url_secrets(text: &str) -> String {
    let patterns = audit_patterns();
    patterns
        .url
        .replace_all(text, |caps: &Captures<'_>| {
            let scheme = group(caps, 1);
            let authority = group(caps, 2);
            let path = group(caps, 3);
            let rest = group(caps, 4);
            let host = match authority.rfind('@') {
                Some(at) => format!("{AUDIT_HIDDEN}@{}", &authority[at + 1..]),
                None => authority.to_owned(),
            };
            let masked_path = path
                .split('/')
                .map(|segment| {
                    if key_like_segment(segment) {
                        AUDIT_HIDDEN
                    } else {
                        segment
                    }
                })
                .collect::<Vec<_>>()
                .join("/");
            let masked_rest = patterns
                .url_param
                .replace_all(rest, |c: &regex::Captures<'_>| {
                    let all = c.get(0).map_or("", |m| m.as_str());
                    let sep = c.get(1).map_or("", |m| m.as_str());
                    let name = c.get(2).map_or("", |m| m.as_str());
                    if is_audit_secret_parameter(name) {
                        format!("{sep}{name}={AUDIT_HIDDEN}")
                    } else {
                        all.to_owned()
                    }
                });
            format!("{scheme}{host}{masked_path}{masked_rest}")
        })
        .into_owned()
}

/// `maskArgs` (`server/admin-activity.ts:121-129`): the value after a credential flag, or after
/// its `=`.
fn mask_args(items: &[Value]) -> Vec<Value> {
    let patterns = audit_patterns();
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let Some(text) = item.as_str() else {
                return item.clone();
            };
            let previous = index.checked_sub(1).and_then(|i| items.get(i));
            if let Some(prev) = previous.and_then(Value::as_str)
                && patterns.flag_only.is_match(prev)
                && is_audit_secret_parameter(prev)
            {
                return Value::String(AUDIT_HIDDEN.to_owned());
            }
            if let Some(caps) = patterns.flag_inline.captures(text)
                && let Some(flag) = caps.get(1).map(|m| m.as_str())
                && is_audit_secret_parameter(flag)
            {
                return Value::String(format!("{flag}={AUDIT_HIDDEN}"));
            }
            item.clone()
        })
        .collect()
}

/// `scrub` (`server/admin-activity.ts:131-144`).
fn scrub_audit_value(value: &Value, depth: usize, hide_all: bool) -> Value {
    if crate::js::is_undefined(value) || value.is_null() || value.as_str() == Some("") {
        return value.clone();
    }
    let is_object = value.is_object() || value.is_array();
    if hide_all && !is_object {
        return Value::String(AUDIT_HIDDEN.to_owned());
    }
    if let Some(text) = value.as_str() {
        return Value::String(redact_secrets_in_text(&mask_url_secrets(text)));
    }
    if !is_object {
        return value.clone();
    }
    if depth > 6 {
        return Value::String("[…]".to_owned());
    }
    if let Some(items) = value.as_array() {
        let capped = &items[..items.len().min(100)];
        return Value::Array(
            mask_args(capped)
                .iter()
                .map(|item| scrub_audit_value(item, depth + 1, hide_all))
                .collect(),
        );
    }
    let mut out = Obj::new();
    if let Some(map) = value.as_object() {
        for (key, child) in map {
            let empty_or_null =
                crate::js::is_undefined(child) || child.is_null() || child.as_str() == Some("");
            if is_audit_secret_name(key) && !empty_or_null {
                out.insert(key.clone(), Value::String(AUDIT_HIDDEN.to_owned()));
            } else {
                out.insert(
                    key.clone(),
                    scrub_audit_value(child, depth + 1, hide_all || is_opaque_map(key)),
                );
            }
        }
    }
    Value::Object(out)
}

/// Port of `auditValues` (`server/admin-activity.ts:147-160`): scrubs `before` / `after` maps
/// before writing an admin-activity row to disk.
pub fn audit_values(values: &Obj) -> Obj {
    let mut out = Obj::new();
    for (path, value) in values {
        let segments: Vec<&str> = path.split('.').collect();
        let last = segments.last().copied().unwrap_or(path.as_str());
        let opaque = segments[..segments.len().saturating_sub(1)]
            .iter()
            .any(|segment| is_opaque_map(segment));
        let empty_or_null =
            crate::js::is_undefined(value) || value.is_null() || value.as_str() == Some("");
        let scrubbed = if (is_audit_secret_name(last) || opaque) && !empty_or_null {
            Value::String(AUDIT_HIDDEN.to_owned())
        } else {
            scrub_audit_value(value, 0, is_opaque_map(last))
        };
        let resolved = if crate::js::is_undefined(&scrubbed) {
            Value::Null
        } else {
            scrubbed
        };
        let serialized = crate::js::stringify(&resolved);
        let final_val = if utf16_len(&serialized) > AUDIT_MAX_VALUE_CHARS {
            Value::String("[large value]".to_owned())
        } else {
            resolved
        };
        out.insert(path.clone(), final_val);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Inputs and outputs recorded from the original's `redactSecretsInText` (see `oracle/redact-cases.json`).
    #[test]
    fn matches_the_original_on_recorded_cases() {
        let cases: Vec<(String, String)> =
            serde_json::from_str(include_str!("../tests/data/redact-cases.json"))
                .expect("recorded cases");
        assert!(cases.len() >= 30);
        for (input, expected) in cases {
            assert_eq!(redact_secrets_in_text(&input), expected, "input: {input}");
        }
    }

    #[test]
    fn only_bot_lines_are_scrubbed() {
        let line = |role: &str| {
            crate::js::obj(
                serde_json::json!({ "role": role, "kind": "text", "text": "token=abcdefgh12345678" }),
            )
        };
        assert_eq!(
            get_str(&redact_bot_authored(line("user")), "text"),
            Some("token=abcdefgh12345678")
        );
        assert_eq!(
            get_str(&redact_bot_authored(line("bot")), "text"),
            Some("token=«redacted 16 chars»")
        );
    }

    #[test]
    fn audit_values_matches_admin_activity_redaction_rules() {
        // Secret paths, opaque maps, and count exceptions (`maxTokens`).
        let map = crate::js::obj(serde_json::json!({
            "anthropic.key": "sk-ant-syntholdvalue1234567890",
            "mcpServers.github.env": { "TEAM": "ops" },
            "mcpServers.github.headers": { "Authorization": "Bearer ghp_synth0123456789abcdefghij" },
            "mcpServers.github.url": "https://mcp.example.test",
            "instances.grok.environment": { "KEY": "x" },
            "box.token": "t",
            "rooms.maxTokens": 9,
            "mcpServers.corp.oauth": {
                "clientId": "corp-app",
                "clientSecret": "app-secret-value",
                "scopes": ["mcp"],
            },
        }));
        let scrubbed = audit_values(&map);
        assert_eq!(scrubbed["anthropic.key"], "[hidden]");
        assert_eq!(
            scrubbed["mcpServers.github.env"],
            serde_json::json!({ "TEAM": "[hidden]" })
        );
        assert_eq!(
            scrubbed["mcpServers.github.headers"],
            serde_json::json!({ "Authorization": "[hidden]" })
        );
        assert_eq!(
            scrubbed["mcpServers.github.url"],
            "https://mcp.example.test"
        );
        assert_eq!(
            scrubbed["instances.grok.environment"],
            serde_json::json!({ "KEY": "[hidden]" })
        );
        assert_eq!(scrubbed["box.token"], "[hidden]");
        assert_eq!(scrubbed["rooms.maxTokens"], 9);
        assert_eq!(
            scrubbed["mcpServers.corp.oauth"],
            serde_json::json!({ "clientId": "corp-app", "clientSecret": "[hidden]", "scopes": ["mcp"] })
        );

        // CLI flag arguments, URL secrets, normal slugs/UUIDs, and synthetic secrets in pairing labels.
        let labels = crate::js::obj(serde_json::json!({
            "normal": "Office Laptop",
            "empty": "",
            "scopes": ["admin", "client"],
            "prefixed": "Phone sk-ant-synth0123456789abcdef",
            "assignment": "Script token=synthvalue123456",
            "args": ["-y", "@acme/mcp", "--api-key", "synth_live_9f8e7d6c5b4a3f2e1d0c", "--token=synth_tok_123456", "--verbose", "-k", "synth_short_key", "-p", "8080"],
            "url_query": "https://mcp.example.test/sse?key=abc123def456ghi&mode=fast&access_token=xyz987",
            "url_path": "https://mcp.zapier.com/api/mcp/s/synth_live_9f8e7d6c5b4a3f2e1d0c/sse",
            "url_userinfo": "https://synth_live_9f8e7d6c5b4a3f2e1d0c@mcp.example.com/sse",
            "url_slug": "https://example.com/docs/getting-started-guide-2024",
            "url_uuid": "https://api.example.com/items/4575b1f7-c16c-4afa-82ce-bcc2fdc70374",
            "huge": "a".repeat(2_001),
        }));
        let out = audit_values(&labels);
        assert_eq!(out["normal"], "Office Laptop");
        assert_eq!(out["empty"], "");
        assert_eq!(out["scopes"], serde_json::json!(["admin", "client"]));
        assert_eq!(out["prefixed"], "Phone «redacted 28 chars»");
        assert_eq!(out["assignment"], "Script token=«redacted 16 chars»");
        assert_eq!(
            out["args"],
            serde_json::json!([
                "-y",
                "@acme/mcp",
                "--api-key",
                "[hidden]",
                "--token=[hidden]",
                "--verbose",
                "-k",
                "[hidden]",
                "-p",
                "8080"
            ])
        );
        assert_eq!(
            out["url_query"],
            "https://mcp.example.test/sse?key=[hidden]&mode=fast&access_token=[hidden]"
        );
        assert_eq!(
            out["url_path"],
            "https://mcp.zapier.com/api/mcp/s/[hidden]/sse"
        );
        assert_eq!(out["url_userinfo"], "https://[hidden]@mcp.example.com/sse");
        assert_eq!(
            out["url_slug"],
            "https://example.com/docs/getting-started-guide-2024"
        );
        assert_eq!(
            out["url_uuid"],
            "https://api.example.com/items/4575b1f7-c16c-4afa-82ce-bcc2fdc70374"
        );
        assert_eq!(out["huge"], "[large value]");
    }

    #[test]
    fn linear_redaction_handles_lookaround_edges_and_large_payloads_fast() {
        // Lookbehind/lookahead and quote matching edges.
        assert_eq!(
            redact_secrets_in_text("ask-ant-sk-ant-1234567890123456"),
            "ask-ant-«redacted 23 chars»"
        );
        assert_eq!(
            redact_secrets_in_text("token=\"abcdefgh123456\" unclosed token=\"abcdefgh"),
            "token=\"«redacted 14 chars»\" unclosed token=\"abcdefgh"
        );
        assert_eq!(
            redact_secrets_in_text("--token \"-notsecret\" --token 'secretval'"),
            "--token \"-notsecret\" --token '«redacted 9 chars»'"
        );
        assert_eq!(
            redact_secrets_in_text("foo_key='val123' mysecret=12345678 my_secret=12345678"),
            "foo_key='«redacted 6 chars»' mysecret=12345678 my_secret=«redacted 8 chars»"
        );
        assert_eq!(
            redact_secrets_in_text(
                "Authorization: Basic dXNlcjpwYXNz! Authorization: Basic dXNlcjpwYXNz.tail"
            ),
            "Authorization: Basic «redacted 12 chars»! Authorization: Basic dXNlcjpwYXNz.tail"
        );
        // 512 KiB tool-result payload redacts embedded secrets cleanly.
        let huge = format!(
            "{} key=sk-ant-abcdefghijklmnop123456 {}",
            "L".repeat(260_000),
            "M".repeat(260_000)
        );
        let redacted = redact_secrets_in_text(&huge);
        assert!(redacted.contains("key=«redacted 29 chars»"));
        assert!(!redacted.contains("sk-ant-abcdefghijklmnop123456"));
    }

    /// What the original's `auditValues` returns for each (`server/admin-activity.ts`, run on v0.1.177): its `i`
    /// flag folds ASCII only, and its `\s` is its own set of white space.
    #[test]
    fn audit_urls_take_letters_and_white_space_as_the_original_does() {
        for (given, expected) in [
            (
                "a\u{17f}sh://tokenAAAA1111BBBB2222@host/p",
                "a\u{17f}sh://[hidden]@host/p",
            ),
            (
                "a\u{212a}ttp://tokenAAAA1111BBBB2222@host/p",
                "a\u{212a}ttp://[hidden]@host/p",
            ),
            (
                "https://h/p?key=abc\u{85}&sig=defdef",
                "https://h/p?key=[hidden]&sig=[hidden]",
            ),
            (
                "https://h/p?key=abc\u{feff}&sig=defdef",
                "https://h/p?key=[hidden]\u{feff}&sig=defdef",
            ),
            ("https://u:pw\u{85}x@h/p", "https://[hidden]@h/p"),
            (
                "https://h\u{feff}/abcdef0123456789abcd/x",
                "https://h\u{feff}/abcdef0123456789abcd/x",
            ),
        ] {
            let scrubbed = audit_values(&crate::js::obj(serde_json::json!({ "a": given })));
            assert_eq!(scrubbed["a"], expected, "given: {given:?}");
        }
    }
}
