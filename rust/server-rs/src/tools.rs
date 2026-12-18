//! A tool call in the words a person reads: the preview of its input and of its result
//! (`toolDetailPreview`, `server/tool-summary.ts`), a command's one-line summary (`commandSummary`),
//! and the step the status line shows for it (`toolStep`, `server/step-summary.ts`).
//!
//! Security, as in the original: every word here is redacted before it is cut, an environment
//! assignment's value never leaves, and a field whose name says it holds a credential is not shown.
//!
//! `tests/data/tool-cases.json` holds what the original makes of 149 calls and results
//! (`scripts/record-tools.mjs`); the tests compare every one.
//!
//! One difference is known and kept out of reach: where the original cuts a text in the middle of a
//! character outside the Basic Multilingual Plane it keeps half of it, which a Rust string cannot
//! hold; the whole character is left out here.

use std::sync::OnceLock;

use openmausbot_storage::js::{JsString, is_js_whitespace};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::js::{WS, slice_utf16, stringify_pretty, utf16_len};
use crate::redact::{mask, redact_secrets_in_text};

/// `STEP_TARGET_MAX`, `COMMAND_SUMMARY_MAX`, `ARG_MAX`.
const TARGET_MAX: usize = 60;
const SUMMARY_MAX: usize = 200;
const ARG_MAX: usize = 40;

fn compile(pattern: &str) -> Regex {
    // INFALLIBLE: every pattern is a constant, compiled by the tests below.
    Regex::new(pattern).expect("constant tool pattern")
}

macro_rules! pattern {
    ($name:ident, $pattern:expr) => {
        fn $name() -> &'static Regex {
            static RE: OnceLock<Regex> = OnceLock::new();
            RE.get_or_init(|| compile(&$pattern))
        }
    };
}

/// The original's `i` flag folds ASCII only. This engine's also folds two letters onto ASCII ones
/// (the long s and the Kelvin sign), so a text holding either is matched with them set aside.
fn ascii_folded(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains(['\u{17F}', '\u{212A}']) {
        std::borrow::Cow::Owned(text.replace(['\u{17F}', '\u{212A}'], "\u{E0FF}"))
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

fn matches(pattern: &Regex, text: &str) -> bool {
    pattern.is_match(&ascii_folded(text))
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// `text.slice(0, units)`, a character cut in half left out.
fn prefix(text: &str, units: usize) -> String {
    let cut = slice_utf16(text, 0, units);
    match cut.strip_suffix('\u{FFFD}') {
        Some(whole) if !text.starts_with(&cut) => whole.to_owned(),
        _ => cut,
    }
}

// ---- redaction of a whole value (`server/redact.ts`) ------------------------------------------

/// `isSecretName`.
pub fn is_secret_name(name: &str) -> bool {
    let lower = JsString::from_units(name.encode_utf16().collect())
        .to_lowercase()
        .to_string_lossy();
    if lower == "omb_gate_upstream"
        || lower == "omb_remote_mcp_server"
        || lower.starts_with("omb_remote_mcp_config_")
    {
        return true;
    }
    const PARTS: [&str; 8] = [
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "authorization",
        "auth_token",
    ];
    if PARTS.iter().any(|part| lower.contains(part)) {
        return true;
    }
    // `/(^|[_.-])keys?$/`.
    let stem = lower
        .strip_suffix("keys")
        .or_else(|| lower.strip_suffix("key"));
    stem.is_some_and(|stem| stem.is_empty() || stem.ends_with(['_', '.', '-']))
}

/// `Object.entries` order: keys that are array indices first, by number, then the rest as written.
fn js_entries(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let index = |key: &str| {
        (key == "0" || (!key.starts_with('0') && key.bytes().all(|b| b.is_ascii_digit())))
            .then(|| key.parse::<u32>().ok())
            .flatten()
            .filter(|n| *n < u32::MAX)
    };
    let mut numbered: Vec<(u32, (&String, &Value))> = map
        .iter()
        .filter_map(|entry| index(entry.0).map(|n| (n, entry)))
        .collect();
    numbered.sort_by_key(|(n, _)| *n);
    numbered
        .into_iter()
        .map(|(_, entry)| entry)
        .chain(map.iter().filter(|entry| index(entry.0).is_none()))
        .collect()
}

/// `redactSecrets`: every string through the content pass, a value under a credential's name masked
/// whole, and a `{ name, value }` entry of a list judged by its name.
pub fn redact_secrets(input: &Value, depth: usize) -> Value {
    match input {
        Value::String(text) => json!(redact_secrets_in_text(text)),
        Value::Array(items) if depth <= 12 => Value::Array(
            items
                .iter()
                .map(|item| match item {
                    Value::Object(entry) => {
                        match (
                            entry.get("name").and_then(Value::as_str),
                            entry.get("value").and_then(Value::as_str),
                        ) {
                            (Some(name), Some(value)) => {
                                let mut entry = entry.clone();
                                entry.insert(
                                    "value".into(),
                                    json!(if is_secret_name(name) {
                                        mask(value)
                                    } else {
                                        redact_secrets_in_text(value)
                                    }),
                                );
                                Value::Object(entry)
                            }
                            _ => redact_secrets(item, depth + 1),
                        }
                    }
                    other => redact_secrets(other, depth + 1),
                })
                .collect(),
        ),
        Value::Object(map) if depth <= 12 => Value::Object(
            js_entries(map)
                .into_iter()
                .map(|(key, value)| {
                    let shown = match value {
                        Value::String(text) if is_secret_name(key) => json!(mask(text)),
                        other => redact_secrets(other, depth + 1),
                    };
                    (key.clone(), shown)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

// ---- `toolDetailPreview` ------------------------------------------------------------------------

pattern!(binary_text, format!(r"(?i)^data:[^,{WS}]+;base64,"));
pattern!(json_text, format!(r"^[{WS}]*[\[{{]"));
pattern!(
    hidden_key,
    r"(?i)token|secret|password|passwd|cookie|authorization|api[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?key|(?:^|[_.-])keys?$"
);
pattern!(binary_key, r"(?i)^(?:data|base64|blob)$");

struct Budget {
    items: i64,
    text: i64,
}

fn bounded(item: &Value, depth: usize, budget: &mut Budget) -> Value {
    budget.items -= 1;
    if budget.items < 0 || depth > 6 {
        return json!("[additional data omitted]");
    }
    match item {
        Value::String(text) => {
            let length = i64::try_from(utf16_len(text)).unwrap_or(i64::MAX);
            if length > budget.text {
                return json!("[large content omitted]");
            }
            if matches(binary_text(), text) {
                return json!("[binary content omitted]");
            }
            if json_text().is_match(text)
                && let Ok(parsed) = serde_json::from_str::<Value>(text)
            {
                return bounded(&parsed, depth + 1, budget);
            }
            budget.text -= length;
            item.clone()
        }
        Value::Array(items) => {
            let mut shown: Vec<Value> = items
                .iter()
                .take(40)
                .map(|child| bounded(child, depth + 1, budget))
                .collect();
            if items.len() > 40 {
                shown.push(json!("[additional items omitted]"));
            }
            Value::Array(shown)
        }
        Value::Object(map) => {
            let entries = js_entries(map);
            let mut shown = Map::new();
            for (key, child) in entries.iter().take(40) {
                let value = if matches(hidden_key(), key) {
                    json!("[redacted]")
                } else if child.is_string() && matches(binary_key(), key) {
                    json!("[binary content omitted]")
                } else {
                    bounded(child, depth + 1, budget)
                };
                shown.insert((*key).clone(), value);
            }
            if entries.len() > 40 {
                shown.insert("…".into(), json!("[additional fields omitted]"));
            }
            Value::Object(shown)
        }
        other => other.clone(),
    }
}

/// `toolDetailPreview`: a tool's input or result as a person may read it. `None`: nothing to show.
pub fn tool_detail_preview(value: &Value) -> Option<String> {
    let mut budget = Budget {
        items: 200,
        text: 256_000,
    };
    let safe = redact_secrets(&bounded(value, 0, &mut budget), 0);
    let text = match &safe {
        Value::String(text) => text.clone(),
        other => stringify_pretty(other),
    };
    if js_trim(&text).is_empty() || text == "{}" || text == "[]" {
        return None;
    }
    Some(if utf16_len(&text) > 6_000 {
        format!("{}\n[… preview shortened]", prefix(&text, 6_000))
    } else {
        text
    })
}

/// `commandSummary`: a call's `command`, on one line, redacted, at most 200 units.
pub fn command_summary(input: &Value) -> Option<String> {
    let command = input.as_object()?.get("command")?.as_str()?;
    // `/\s*[\r\n]+\s*/g`: a run of white space that holds a line break reads as one space.
    let mut one_line = String::with_capacity(command.len());
    let mut run = String::new();
    let close = |run: &mut String, out: &mut String| {
        if run.contains(['\r', '\n']) {
            out.push(' ');
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in command.chars() {
        if is_js_whitespace(c) {
            run.push(c);
        } else {
            close(&mut run, &mut one_line);
            one_line.push(c);
        }
    }
    close(&mut run, &mut one_line);
    Some(prefix(
        js_trim(&redact_secrets_in_text(&one_line)),
        SUMMARY_MAX,
    ))
}

// ---- `toolStep` ---------------------------------------------------------------------------------

/// `LiveStep`: what one tool call works on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveStep {
    pub activity: &'static str,
    pub target: String,
    pub detail: Option<String>,
}

impl LiveStep {
    pub fn to_json(&self) -> Value {
        let mut step = json!({ "activity": self.activity, "target": self.target });
        if let (Some(detail), Some(fields)) = (&self.detail, step.as_object_mut()) {
            fields.insert("detail".into(), json!(detail));
        }
        step
    }
}

/// `cut` of `step-summary.ts`: control characters and white space as single spaces, redacted, and an
/// ellipsis in place of what is past the limit.
fn cut(text: &str, limit: usize) -> String {
    let mut flat = String::with_capacity(text.len());
    let mut gap = false;
    for c in text.chars() {
        if c.is_control() || is_js_whitespace(c) {
            gap = true;
        } else {
            if gap && !flat.is_empty() {
                flat.push(' ');
            }
            gap = false;
            flat.push(c);
        }
    }
    let clean = redact_secrets_in_text(&flat);
    if utf16_len(&clean) > limit {
        format!(
            "{}…",
            prefix(&clean, limit - 1).trim_end_matches(is_js_whitespace)
        )
    } else {
        clean
    }
}

pattern!(
    assignment,
    format!(
        r#"(^|[{WS};&|(`])([A-Za-z_][A-Za-z0-9_]*)=(?:«redacted [0-9]+ chars»|"(?:[^"\\]|\\[^\n\r\x{{2028}}\x{{2029}}])*"|'[^']*'|[^{WS};&|)`]*)"#
    )
);

/// `maskAssignments`: an environment assignment keeps its name, never its value.
pub fn mask_assignments(command: &str) -> String {
    assignment().replace_all(command, "${1}${2}=…").into_owned()
}

fn split_segments(command: &str) -> Vec<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut depth = 0usize;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(open) = quote {
            current.push(c);
            if c == open {
                quote = None;
            } else if c == '\\' && open == '"' && i + 1 < chars.len() {
                i += 1;
                current.push(chars[i]);
            }
            i += 1;
            continue;
        }
        if matches!(c, '\'' | '"' | '`') {
            quote = Some(c);
            current.push(c);
            i += 1;
            continue;
        }
        if c == '\\' && i + 1 < chars.len() {
            current.push(c);
            i += 1;
            current.push(chars[i]);
            i += 1;
            continue;
        }
        if c == '(' {
            depth += 1;
        } else if c == ')' {
            depth = depth.saturating_sub(1);
        }
        let before = i.checked_sub(1).map(|at| chars[at]);
        let redirect =
            c == '&' && (matches!(before, Some('>' | '<')) || chars.get(i + 1) == Some(&'>'));
        if depth == 0 && !redirect && matches!(c, ';' | '|' | '&' | '\n') {
            out.push(std::mem::take(&mut current));
            i += 1;
            continue;
        }
        current.push(c);
        i += 1;
    }
    out.push(current);
    out.iter()
        .map(|segment| js_trim(segment).to_owned())
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn split_words(segment: &str) -> Vec<String> {
    // A backslash escapes only what a POSIX shell would read as syntax, so a Windows path keeps its separators.
    const IN_QUOTES: [char; 4] = ['"', '\\', '$', '`'];
    const BARE: [char; 13] = [
        '"', '\\', '$', '`', '\'', ' ', '&', '|', ';', '(', ')', '<', '>',
    ];
    let chars: Vec<char> = segment.chars().collect();
    let mut out = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if let Some(open) = quote {
            if c == open {
                quote = None;
            } else if c == '\\' && open == '"' && next.is_some_and(|n| IN_QUOTES.contains(&n)) {
                i += 1;
                word.push(chars[i]);
            } else {
                word.push(c);
            }
            i += 1;
            continue;
        }
        if matches!(c, '\'' | '"') {
            quote = Some(c);
            started = true;
            i += 1;
            continue;
        }
        if c == '\\' && next.is_some_and(|n| BARE.contains(&n)) {
            i += 1;
            word.push(chars[i]);
            started = true;
            i += 1;
            continue;
        }
        if is_js_whitespace(c) {
            if started {
                out.push(std::mem::take(&mut word));
            }
            word.clear();
            started = false;
            i += 1;
            continue;
        }
        word.push(c);
        started = true;
        i += 1;
    }
    if started {
        out.push(word);
    }
    out
}

pattern!(assignment_word, r"^[A-Za-z_][A-Za-z0-9_]*=");
pattern!(short_flag, r"^-[A-Za-z]$");
pattern!(numeric_value, r"^[0-9][A-Za-z0-9_.]*$");
pattern!(duration, r"^[0-9]+(?:\.[0-9]+)?[smhd]?$");
pattern!(
    interpreter,
    r"(?i)^(?:python[0-9.]*|pypy[0-9.]*|node|nodejs|deno|bun|ruby|perl|php|Rscript|tsx|ts-node|osascript|pwsh|powershell|cmd|lua|julia|java|sh|bash|zsh|dash|ksh|fish)$"
);
pattern!(
    script,
    r"(?i)\.(?:py|js|mjs|cjs|ts|mts|tsx|sh|bash|zsh|rb|pl|php|lua|r|jl|ps1|jar)$"
);
pattern!(shell_inline, r"^-[a-z]*c[a-z]*$");
pattern!(powershell_inline, r"(?i)^-(?:c|command)$");
pattern!(cmd_inline, r"(?i)^/c$");
pattern!(interpreter_option, r"^-[WXI]$");
pattern!(runs_a_task, r"^(?:run|test|task)$");
pattern!(git_folder_flag, r"^-[Cc]$");
pattern!(web_address, r"(?i)^https?://");

const SHELLS: [&str; 6] = ["sh", "bash", "zsh", "dash", "ksh", "fish"];
const WRAPPERS: [&str; 16] = [
    "sudo",
    "doas",
    "env",
    "nice",
    "ionice",
    "timeout",
    "stdbuf",
    "nohup",
    "time",
    "exec",
    "command",
    "builtin",
    "caffeinate",
    "xvfb-run",
    "chronic",
    "unbuffer",
];
const PREPARING: [&str; 24] = [
    "cd",
    "pushd",
    "popd",
    "export",
    "set",
    "unset",
    "source",
    ".",
    "alias",
    "true",
    ":",
    "shopt",
    "ulimit",
    "umask",
    "trap",
    "mkdir",
    "touch",
    "clear",
    "nvm",
    "pyenv",
    "conda",
    "deactivate",
    "chmod",
    "eval",
];
const PLUMBING: [&str; 29] = [
    "echo", "printf", "cat", "tee", "head", "tail", "grep", "egrep", "rg", "sort", "uniq", "wc",
    "sed", "awk", "cut", "tr", "jq", "xargs", "less", "more", "column", "sleep", "date", "wait",
    "test", "[", "ls", "pwd", "which",
];
const RUNNERS: [&str; 10] = [
    "npm", "pnpm", "yarn", "bun", "uv", "poetry", "pdm", "hatch", "deno", "pipenv",
];
const RUNNER_VERBS: [&str; 6] = ["run", "exec", "x", "dlx", "run-script", "task"];

/// The option letters of a wrapper that take a value.
fn wrapper_value_flags(name: &str) -> &'static str {
    match name {
        "sudo" => "ugCDhprtUT",
        "doas" => "uC",
        "env" => "uSC",
        "nice" => "n",
        "ionice" => "cnp",
        "timeout" => "sk",
        "stdbuf" => "ioe",
        _ => "",
    }
}

fn is_assignment(word: &str) -> bool {
    assignment_word().is_match(word)
}

fn is_flag(word: &str) -> bool {
    word.starts_with('-') && word.chars().count() > 1
}

/// `baseName`: a path's last part.
fn base_name(word: &str) -> &str {
    word.trim_end_matches(['\\', '/'])
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(word)
}

fn program_name(word: &str) -> String {
    let name = base_name(word);
    let exe = name
        .len()
        .checked_sub(4)
        .filter(|at| name.is_char_boundary(*at) && name[*at..].eq_ignore_ascii_case(".exe"));
    exe.map_or(name, |at| &name[..at]).to_owned()
}

fn program_of(words: &[String]) -> Option<(String, &[String])> {
    let mut i = 0;
    loop {
        while words.get(i).is_some_and(|word| is_assignment(word)) {
            i += 1;
        }
        let name = program_name(words.get(i)?);
        if !WRAPPERS.contains(&name.as_str()) {
            return Some((name, &words[i + 1..]));
        }
        i += 1;
        while words
            .get(i)
            .is_some_and(|word| is_flag(word) || is_assignment(word))
        {
            let flag = &words[i];
            i += 1;
            let letter = flag.chars().nth(1).unwrap_or(' ');
            if short_flag().is_match(flag)
                && (wrapper_value_flags(&name).contains(letter)
                    || numeric_value().is_match(words.get(i).map_or("", String::as_str)))
            {
                i += 1;
            }
        }
        if name == "timeout" && duration().is_match(words.get(i).map_or("", String::as_str)) {
            i += 1;
        }
    }
}

fn plain_args(args: &[String]) -> Vec<&str> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let word = args[i].as_str();
        if word == "--" {
            i += 1;
            continue;
        }
        if is_flag(word) {
            if short_flag().is_match(word)
                && numeric_value().is_match(args.get(i + 1).map_or("", String::as_str))
            {
                i += 1;
            }
            i += 1;
            continue;
        }
        if !is_assignment(word) && !js_trim(word).is_empty() {
            out.push(word);
        }
        i += 1;
    }
    out
}

/// `siteOf`: a web address's host, without `www.`.
fn site_of(raw: &str) -> Option<String> {
    if !matches(web_address(), raw) {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    let host = parsed.host_str()?;
    let host = match host.get(..4) {
        Some(prefix) if prefix.eq_ignore_ascii_case("www.") => &host[4..],
        _ => host,
    };
    (!host.is_empty()).then(|| host.to_owned())
}

fn short_arg(word: &str) -> String {
    if let Some(site) = site_of(word) {
        return site;
    }
    let name = if word.contains(['\\', '/']) {
        base_name(word)
    } else {
        word
    };
    if utf16_len(name) > ARG_MAX {
        format!("{}…", prefix(name, ARG_MAX - 1))
    } else {
        name.to_owned()
    }
}

fn interpreter_target(name: &str, args: &[String]) -> String {
    let lower = name.to_ascii_lowercase();
    let inline_flag: Option<&Regex> = if SHELLS.contains(&name) {
        Some(shell_inline())
    } else {
        match lower.as_str() {
            "pwsh" | "powershell" => Some(powershell_inline()),
            "cmd" => Some(cmd_inline()),
            _ => None,
        }
    };
    if let Some(flag) = inline_flag
        && let Some(at) = args.iter().position(|word| matches(flag, word))
        && args.get(at + 1).is_some_and(|script| !script.is_empty())
    {
        return command_target(&args[at + 1..].join(" ")).unwrap_or_else(|| name.to_owned());
    }
    let mut i = 0;
    while i < args.len() {
        let word = args[i].as_str();
        let following = args.get(i + 1).filter(|next| !next.is_empty());
        if word == "-m"
            && let Some(module) = following
        {
            return module.clone();
        }
        if matches!(word, "-c" | "-e" | "--eval" | "-p" | "--print") {
            return name.to_owned();
        }
        if word == "-jar"
            && let Some(jar) = following
        {
            return base_name(jar).to_owned();
        }
        if interpreter_option().is_match(word) {
            i += 2;
            continue;
        }
        if is_flag(word) {
            i += 1;
            continue;
        }
        if matches!(name, "deno" | "bun") && runs_a_task().is_match(word) {
            let rest = plain_args(&args[i + 1..]);
            return match rest.first() {
                Some(first) if matches(script(), first) => base_name(first).to_owned(),
                Some(first) => format!("{name} {word} {}", short_arg(first)),
                None => format!("{name} {word}"),
            };
        }
        return if matches(script(), word) || word.contains(['\\', '/']) {
            base_name(word).to_owned()
        } else if name == "bun" {
            format!("bun {}", short_arg(word))
        } else {
            base_name(word).to_owned()
        };
    }
    name.to_owned()
}

fn segment_target(segment: &str) -> Option<String> {
    let trimmed = js_trim(segment);
    if trimmed.len() >= 2 && trimmed.starts_with('(') && trimmed.ends_with(')') {
        return command_target(&trimmed[1..trimmed.len() - 1]);
    }
    let words = split_words(segment);
    let (name, args) = program_of(&words)?;
    if name.is_empty() {
        return None;
    }
    if matches(script(), &name) {
        return Some(name);
    }
    if matches(interpreter(), &name) {
        return Some(interpreter_target(&name, args));
    }
    let kept: Vec<String>;
    let args = if name == "git" {
        // A folder named with -C is no part of what git is asked to do.
        kept = args
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                !i.checked_sub(1)
                    .is_some_and(|before| git_folder_flag().is_match(&args[before]))
            })
            .map(|(_, word)| word.clone())
            .collect();
        kept.as_slice()
    } else {
        args
    };
    let plain = plain_args(args);
    if let Some(site) = plain.iter().find_map(|word| site_of(word)) {
        return Some(format!("{name} {site}"));
    }
    let Some(first) = plain.first() else {
        return Some(name);
    };
    if RUNNERS.contains(&name.as_str())
        && RUNNER_VERBS.contains(first)
        && let Some(second) = plain.get(1)
    {
        return Some(format!("{name} {first} {}", short_arg(second)));
    }
    Some(format!("{name} {}", short_arg(first)))
}

fn segment_program(segment: &str) -> String {
    let words = split_words(segment.strip_prefix('(').unwrap_or(segment));
    program_of(&words).map_or_else(String::new, |(name, _)| name)
}

pattern!(redaction, r"«redacted [0-9]+ chars»");

/// `commandTarget`: the program a command is about and what it works on, past the ones that only
/// prepare or pass output along.
pub fn command_target(command: &str) -> Option<String> {
    let segments = split_segments(&redaction().replace_all(command, "«redacted»"));
    if segments.is_empty() {
        return None;
    }
    let names: Vec<String> = segments
        .iter()
        .map(|segment| segment_program(segment))
        .collect();
    let preparing = |name: &String| PREPARING.contains(&name.as_str());
    let main = names.iter().position(|name| {
        !name.is_empty() && !preparing(name) && !PLUMBING.contains(&name.as_str())
    });
    let fallback = names
        .iter()
        .position(|name| !name.is_empty() && !preparing(name));
    let target = segment_target(&segments[main.or(fallback).unwrap_or(0)])?;
    (!target.is_empty()).then(|| cut(&target, TARGET_MAX))
}

/// `parsedInput`: a preview read back as the value it shows, when it is one.
enum Parsed {
    Text(String),
    Value(Value),
}

fn parsed_input(input: Option<&str>) -> Option<Parsed> {
    let input = input.filter(|input| !js_trim(input).is_empty())?;
    Some(match serde_json::from_str::<Value>(input) {
        Ok(Value::String(text)) => Parsed::Text(text),
        Ok(value @ (Value::Object(_) | Value::Array(_))) => Parsed::Value(value),
        _ => Parsed::Text(input.to_owned()),
    })
}

fn input_field(parsed: Option<&Parsed>, names: &[&str]) -> Option<String> {
    for name in names {
        match parsed {
            Some(Parsed::Value(value)) => {
                if let Some(text) = value.get(name).and_then(Value::as_str)
                    && !js_trim(text).is_empty()
                {
                    return Some(text.to_owned());
                }
            }
            Some(Parsed::Text(text)) => {
                // A preview that is not whole JSON still says `"name": "value"`.
                let field = compile(&format!(
                    r#""{}"[{WS}]*:[{WS}]*"((?:[^"\\]|\\[^\n\r\x{{2028}}\x{{2029}}])*)""#,
                    regex::escape(name)
                ));
                if let Some(found) = field.captures(text)
                    && let Ok(Value::String(value)) =
                        serde_json::from_str::<Value>(&format!("\"{}\"", &found[1]))
                    && !js_trim(&value).is_empty()
                {
                    return Some(value);
                }
            }
            None => {}
        }
    }
    None
}

/// `progressFile`: a path's last part, without control characters and at most 60 units.
pub fn progress_file(path: &str) -> Option<String> {
    let name: String = base_name(path)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let name = js_trim(&name);
    if name.is_empty() {
        return None;
    }
    Some(if utf16_len(name) > 60 {
        format!("{}…", prefix(name, 57))
    } else {
        name.to_owned()
    })
}

pattern!(
    web_search,
    r"(?i)web[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?search|search[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?(?:the[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?)?web|google[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?search|brave[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?search|bing[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?search|tavily|exa[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?search|duckduckgo|perplexity|internet[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?search"
);
pattern!(
    fetch,
    r"(?i)fetch|read[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?page|read[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?url|get[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?page|scrape|crawl"
);
pattern!(
    write,
    r"(?i)^(?:write|write[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?file|create[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?file)$"
);
pattern!(
    edit,
    r"(?i)^(?:edit|multi[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?edit|notebook[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?edit|str[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?replace|replace|apply[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?patch)$"
);
pattern!(
    read,
    r"(?i)^(?:read|read[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?file|view|open[^\n\r\x{2028}\x{2029}\x{10000}-\x{10FFFF}]?file)$"
);
pattern!(mcp_prefix, r"^mcp__[^\n\r\x{2028}\x{2029}]+?__");

fn with_detail(mut step: LiveStep, detail: Option<&str>) -> LiveStep {
    let shown = detail
        .filter(|detail| !detail.is_empty())
        .map_or_else(String::new, |detail| cut(detail, SUMMARY_MAX));
    if !shown.is_empty() && shown != step.target {
        step.detail = Some(shown);
    }
    step
}

/// `toolStep`: the step of a call as its start event names it (`title`, `summary`, `input`).
pub fn tool_step(title: &str, summary: Option<&str>, input: Option<&str>) -> Option<LiveStep> {
    let title = js_trim(&mcp_prefix().replace(title, "")).to_owned();
    let parsed = parsed_input(input);
    if let Some(summary) = summary.filter(|summary| !js_trim(summary).is_empty()) {
        let target = command_target(summary).filter(|target| !target.is_empty())?;
        return Some(with_detail(
            LiveStep {
                activity: "command",
                target,
                detail: None,
            },
            Some(&mask_assignments(summary)),
        ));
    }
    if matches(web_search(), &title) {
        let query = match &parsed {
            Some(Parsed::Text(text))
                if !text.trim_start_matches(is_js_whitespace).starts_with('{') =>
            {
                Some(text.clone())
            }
            _ => input_field(
                parsed.as_ref(),
                &["query", "q", "search_query", "searchQuery"],
            ),
        }
        .filter(|query| !query.is_empty())?;
        let target = cut(&query, TARGET_MAX);
        if target.is_empty() {
            return None;
        }
        return Some(with_detail(
            LiveStep {
                activity: "web",
                target,
                detail: None,
            },
            Some(&query),
        ));
    }
    if let Some(address) = input_field(parsed.as_ref(), &["url", "uri", "href", "link"])
        && matches(fetch(), &title)
    {
        let address = js_trim(&address);
        let site = site_of(address)?;
        let page = url::Url::parse(address).ok()?;
        let host = page.host_str().unwrap_or("");
        let host = match host.get(..4) {
            Some(prefix) if prefix.eq_ignore_ascii_case("www.") => &host[4..],
            _ => host,
        };
        let path = if page.path() == "/" { "" } else { page.path() };
        return Some(with_detail(
            LiveStep {
                activity: "fetch",
                target: cut(&site, TARGET_MAX),
                detail: None,
            },
            Some(&format!("{host}{path}")),
        ));
    }
    if title == "edit"
        && let Some(Parsed::Value(Value::Array(changes))) = &parsed
        && let Some(path) = changes
            .iter()
            .find_map(|change| change.get("path").and_then(Value::as_str))
    {
        let added = changes
            .iter()
            .all(|change| change.pointer("/kind/type").and_then(Value::as_str) == Some("add"));
        let file = progress_file(path)?;
        return Some(LiveStep {
            activity: if added { "write" } else { "edit" },
            target: cut(&file, TARGET_MAX),
            detail: None,
        });
    }
    let activity = if matches(write(), &title) {
        "write"
    } else if matches(edit(), &title) {
        "edit"
    } else if matches(read(), &title) {
        "read"
    } else {
        return None;
    };
    let path = input_field(
        parsed.as_ref(),
        &["file_path", "notebook_path", "path", "filePath", "file"],
    )?;
    let file = progress_file(&path)?;
    Some(LiveStep {
        activity,
        target: cut(&file, TARGET_MAX),
        detail: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `{ name, input, summary, preview, step }` and `{ output, preview }`, recorded from the original
    /// by `scripts/record-tools.mjs`.
    #[test]
    fn matches_the_original_on_every_recorded_case() {
        let cases: Vec<Value> = serde_json::from_str(include_str!("../tests/data/tool-cases.json"))
            .expect("recorded cases");
        assert!(cases.len() >= 140);
        let mut wrong = Vec::new();
        for case in &cases {
            if let Some(output) = case.get("output") {
                let got = tool_detail_preview(output).map_or(Value::Null, Value::String);
                if got != case["preview"] {
                    wrong.push(format!(
                        "output: {output}\n  preview: {got}\n  wanted:  {}",
                        case["preview"]
                    ));
                }
                continue;
            }
            let name = case["name"].as_str().unwrap_or("");
            let input = &case["input"];
            let summary = command_summary(input);
            let preview = tool_detail_preview(input);
            let step = tool_step(name, summary.as_deref(), preview.as_deref());
            let got = json!({
                "summary": summary,
                "preview": preview,
                "step": step.map(|step| step.to_json()),
            });
            let wanted = json!({ "summary": case["summary"], "preview": case["preview"], "step": case["step"] });
            if got != wanted {
                wrong.push(format!(
                    "{name} {input}\n  got:    {got}\n  wanted: {wanted}"
                ));
            }
        }
        assert!(
            wrong.is_empty(),
            "{} of {} cases differ:\n{}",
            wrong.len(),
            cases.len(),
            wrong.join("\n")
        );
    }

    #[test]
    fn a_credentials_name_hides_its_value() {
        for name in [
            "API_TOKEN",
            "my-secret",
            "Password",
            "x.key",
            "KEYS",
            "auth_token",
            "OMB_GATE_UPSTREAM",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in ["monkey", "keyboard", "plain", "tok"] {
            assert!(!is_secret_name(name), "{name}");
        }
        assert_eq!(
            redact_secrets(
                &json!({ "env": [{ "name": "API_TOKEN", "value": "abcd" }], "note": "password=hunter2hunter2", "key": "v" }),
                0
            ),
            json!({ "env": [{ "name": "API_TOKEN", "value": "«redacted 4 chars»" }], "note": "password=«redacted 14 chars»", "key": "«redacted 1 chars»" })
        );
    }
}
