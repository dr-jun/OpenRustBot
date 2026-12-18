//! Plain words for an engine's failure, shared by every driver (`server/drivers/engine-errors.ts`,
//! with `toolCountLimitFromError` of `server/tool-count-limit.ts` for a failure in words).
//!
//! # What kinds there are
//!
//! A raw failure is one [`EngineFailureKind`] or none, read in this order from its HTTP status
//! ([`http_status_of`]: "(status 402 …)", "xAI HTTP 402: …", "API Error: 529 …") and its words:
//!
//! | Kind | Read from | The sentence carries |
//! | --- | --- | --- |
//! | `credits` | 402, or words of no credit or payment | the provider's reason |
//! | `usage_limit` | the words of a usage limit | the reason; with a reset, when and in which zone (keyed) |
//! | `overloaded` | 529, or "overloaded" | the status and reason |
//! | `rate_limit` | 429 | the status and reason |
//! | `tool_schema` | a refused tool parameters schema | the tool's name, and whether it is too large |
//! | `tool_count` | a refused number of tools | the limit (keyed) |
//! | `model_no_route` | an engine with no route to its model | the model (keyed) |
//! | `server` | any other 5xx | the status and reason |
//! | `refused` | any other status | the status and reason |
//!
//! Each sentence keeps the words [`crate::retry::classify_error`] reads, so retries, account
//! switching and health codes stay as they were for the raw text. Which kinds are tried again is
//! not decided here: see [`crate::retry`] and [`crate::routine_recovery`].
//!
//! A reply that is only a provider's error body ([`error_reply_failure`]) ends its turn as one of
//! three stop reasons: `auth_required` with `setup` (credits), `quota` with `limit: "engine"` (a
//! usage limit, or a 429 whose wait is longer than an engine waits out by itself), `rpc_error`
//! (anything else).
//!
//! The clock, the host's time zone and `OMB_ACP_LIMIT_QUIET_MS` are arguments.
//!
//! Not ported: `toolCountLimitFromError` for an error that is an object (its `message`,
//! `data.message`, `data.details`); only its words are read here.

use serde_json::Value;

use crate::js::{Obj, slice_utf16, trim, utf16_len};
use crate::js_text::{
    is_space, is_time_zone, json_parse, number_string, number_value, one_spaced, pattern,
    reset_words, test, units,
};
use crate::notices::{Failure, ServerText, chat_notice, notice_failure, params};
use crate::redact::redact_secrets_in_text;
use crate::retry::{is_model_no_route, is_usage_limit};

/// `DEFAULT_LIMIT_QUIET_MS`: how long an engine may stay quiet after a model request failed on a
/// limit before the turn is ended as a usage limit.
pub const DEFAULT_LIMIT_QUIET_MS: f64 = 2.0 * 60_000.0;

/// The environment variable that overrides [`DEFAULT_LIMIT_QUIET_MS`].
pub const LIMIT_QUIET_ENV: &str = "OMB_ACP_LIMIT_QUIET_MS";

/// `limitQuietMs`, given the value of [`LIMIT_QUIET_ENV`]: that number when it is finite and more
/// than zero, else the default.
pub fn limit_quiet_ms(env: Option<&str>) -> f64 {
    match env.and_then(openmausbot_runtime::js::to_number) {
        Some(ms) if ms.is_finite() && ms > 0.0 => ms,
        _ => DEFAULT_LIMIT_QUIET_MS,
    }
}

/// `usageLimitWait`: a 429 whose wait is longer than any engine retries on its own is a usage
/// limit, not a short rate limit.
pub fn usage_limit_wait(
    status: Option<f64>,
    wait_ms: Option<f64>,
    quiet_env: Option<&str>,
) -> bool {
    status == Some(429.0) && wait_ms.unwrap_or(0.0) > limit_quiet_ms(quiet_env)
}

/// `EngineFailureKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineFailureKind {
    Credits,
    UsageLimit,
    RateLimit,
    Overloaded,
    Server,
    ToolSchema,
    ToolCount,
    ModelNoRoute,
    Refused,
}

impl EngineFailureKind {
    pub const ALL: [Self; 9] = [
        Self::Credits,
        Self::UsageLimit,
        Self::RateLimit,
        Self::Overloaded,
        Self::Server,
        Self::ToolSchema,
        Self::ToolCount,
        Self::ModelNoRoute,
        Self::Refused,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Credits => "credits",
            Self::UsageLimit => "usage_limit",
            Self::RateLimit => "rate_limit",
            Self::Overloaded => "overloaded",
            Self::Server => "server",
            Self::ToolSchema => "tool_schema",
            Self::ToolCount => "tool_count",
            Self::ModelNoRoute => "model_no_route",
            Self::Refused => "refused",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
}

// A provider refusing for want of credit or payment, in its own words (402 is read from the status).
pattern!(
    out_of_credits,
    r"\bpayment required\b|\binsufficient (?:account )?(?:funds|balance|credits?)\b|\b(?:credit|account) balance is too low\b|\bout of credits?\b|\bno credits? (?:left|remaining)\b|\bused all (?:available |of (?:your|its) )?credits\b",
    true
);
// A provider refusing a tool's parameters schema: Moonshot's, OpenAI's, Anthropic's, Gemini's, Bedrock's.
pattern!(
    tool_schema,
    r"moonshot flavou?red json schema|schema exceeds maximum allowed size|invalid schema for function\b|\btools\.\d+\.custom\.input_schema\b|function_declarations\[\d+\]\.parameters|\btoolSpec\.inputSchema\b",
    true
);
pattern!(
    schema_tool_name,
    r#"\b(?:function|tool) ['"`]([\w.:-]{1,128})['"`]"#,
    true
);
pattern!(
    schema_too_large,
    r"exceeds maximum allowed size|\btoo (?:large|long|big)\b",
    true
);
// The model OpenCode names in a no-route refusal; an id may hold a colon.
pattern!(
    no_route_model,
    r"\b(?:Unsupported package for|Variant unavailable for|Cannot initialize|Model unavailable:) (\S+?)[:.]?(?=\s|$)",
    true
);
pattern!(
    status,
    r"\(status (\d{3})\b[^)]*\)|\bHTTP (\d{3})\b|^API Error:? (\d{3})\b",
    true
);
pattern!(
    wrapper_completion,
    r"^provider returned a(?: streaming)? completion error:\s*",
    true
);
pattern!(wrapper_internal, r"^internal error:\s*", true);
pattern!(
    wrapper_status,
    r"^API error \(status \d{3}[^)]*\):?\s*",
    true
);
pattern!(wrapper_api, r"^API Error:?\s*(?:\d{3}\b:?\s*)?", true);
pattern!(wrapper_http, r"^[\w.-]+ HTTP \d{3}:?\s*", true);
// acpRpcError's method context: "(session/prompt, service: session, APIError)".
pattern!(acp_context, r"\s*\([a-z_]+\/[\w/.-]+(?:, [^()]*)?\)$", true);
// A status line's own phrase ("Payment Required", "Overloaded"): it says nothing the sentence does not.
pattern!(status_phrase, r"^(?:[A-Z][a-z]+ ?){1,4}$|^\S+$", false);
pattern!(overloaded, r"\boverloaded\b", true);
// A provider's HTTP error an engine posted as its whole reply: the status, the body, and omp's
// ` retry-after-ms=<n>` when the provider named a wait.
pattern!(
    error_reply,
    r"^([45]\d\d) (\{[\s\S]*\})(?: retry-after-ms=(\d+))?$",
    false
);
pattern!(stop_token, r"^[a-z][a-z0-9_]*$", true);

// "Invalid value for 'tools': maximum number of items is 128.", "Invalid 'tools': array too long.
// Expected an array with maximum length 128", "Too many tools provided. Maximum allowed is 128".
// `tools[3]...` names one tool's own field, never the count.
pattern!(
    tool_count_items,
    r"\btools\b(?![[.])[^\n]{0,80}?\bmaximum (?:number of items|length|allowed|number of tools)\D{0,12}?(\d{1,5})\b",
    true
);
pattern!(
    tool_count_at_most,
    r"\btools\b(?![[.])[^\n]{0,40}?\bat most (\d{1,5}) items\b",
    true
);
pattern!(
    tool_count_of_tools,
    r"\b(?:maximum|max|at most|no more than|up to|limit of)\s+(?:of\s+)?(\d{1,5})\s+tools\b",
    true
);
pattern!(
    tool_count_too_many,
    r"\btoo many tools\b[^\n]{0,80}?\b(?:maximum|max|limit)\b\D{0,24}?(\d{1,5})\b",
    true
);

/// `toolCountLimitFromError` for a failure in words: the tool-count limit a provider's refusal
/// names, or none when the failure is something else.
pub fn tool_count_limit_from_error(text: &str) -> Option<u32> {
    // These patterns count what an emoji can be: they read the text in UTF-16 units.
    let text = units(text);
    let found = [
        tool_count_items(),
        tool_count_at_most(),
        tool_count_of_tools(),
        tool_count_too_many(),
    ]
    .into_iter()
    .find_map(|pattern| pattern.find(&text))?;
    let limit: u32 = found.get(1)?.parse().ok()?;
    (1..=10_000).contains(&limit).then_some(limit)
}

/// `httpStatusOf`: the HTTP status (400 to 599) a failure names in one of the drivers' three forms.
pub fn http_status_of(text: &str) -> Option<u16> {
    let found = status().find(trim(text))?;
    let code: u16 = (1..=3).find_map(|group| found.get(group))?.parse().ok()?;
    (400..=599).contains(&code).then_some(code)
}

/// `jsonMessage`: what a JSON error body says: `error.message`, else `message`, else an `error`
/// that is itself the words; none when the first of these that is there is not a string.
fn json_message(body: &str) -> Option<String> {
    let value = json_parse(body)?;
    let given = |value: Option<&Value>| value.filter(|value| !value.is_null()).cloned();
    let error = value.get("error");
    given(error.and_then(|error| error.get("message")))
        .or_else(|| given(value.get("message")))
        .or_else(|| error.filter(|error| error.is_string()).cloned())?
        .as_str()
        .map(str::to_owned)
}

const REASON_CHARS: usize = 160;

/// `/^(.{20,}?[.!?])\s/`: the first sentence, when it is at least 20 UTF-16 units before its mark.
fn first_sentence(reason: &str) -> Option<&str> {
    let mut before = 0;
    let mut chars = reason.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if before >= 20
            && matches!(c, '.' | '!' | '?')
            && chars.peek().is_some_and(|(_, next)| is_space(*next))
        {
            return Some(&reason[..at + c.len_utf8()]);
        }
        before += c.len_utf16();
    }
    None
}

/// `providerReason`: the provider's own short reason inside a raw error, without the RPC wrapper,
/// status line or method context: its first sentence, redacted, and none for a bare status
/// phrase, a raw body or nothing at all.
pub fn provider_reason(text: &str) -> Option<String> {
    let mut reason = one_spaced(text);
    for wrapper in [
        wrapper_completion(),
        wrapper_internal(),
        wrapper_status(),
        wrapper_api(),
        wrapper_http(),
    ] {
        reason = wrapper.strip_first(&reason);
    }
    reason = trim(&acp_context().strip_first(&reason)).to_owned();
    if reason.starts_with(['{', '[']) {
        reason = json_message(&reason)
            .map(|said| one_spaced(&said))
            .unwrap_or_default();
    }
    if reason.is_empty() || reason.starts_with('<') {
        return None;
    }
    if let Some(first) = first_sentence(&reason) {
        reason = first.to_owned();
    }
    if utf16_len(&reason) > REASON_CHARS {
        // `.replace(/\s+\S*$/, "")`: the last word goes when a cut may have left it in half.
        let mut cut = slice_utf16(&reason, 0, REASON_CHARS - 1);
        if let Some(last_space) = cut.rfind(is_space) {
            let kept = cut[..last_space].trim_end_matches(is_space).len();
            cut.truncate(kept);
        }
        reason = format!("{cut}…");
    }
    let reason = redact_secrets_in_text(&reason).replace('"', "'");
    let reason = reason.trim_end_matches(|c: char| c == '.' || is_space(c));
    (!reason.is_empty() && !test(status_phrase(), reason)).then(|| reason.to_owned())
}

/// `engineFailureKind(text, status)`: what a raw engine failure is, from its HTTP status or its
/// words; none when it is none of these. (The original's default for `status` is
/// [`http_status_of`]`(text)`: see [`engine_failure_kind_of`].)
pub fn engine_failure_kind(text: &str, status: Option<f64>) -> Option<EngineFailureKind> {
    use EngineFailureKind as Kind;
    if status == Some(402.0) || test(out_of_credits(), text) {
        return Some(Kind::Credits);
    }
    if is_usage_limit(text) {
        return Some(Kind::UsageLimit);
    }
    if status == Some(529.0) || test(overloaded(), text) {
        return Some(Kind::Overloaded);
    }
    if status == Some(429.0) {
        return Some(Kind::RateLimit);
    }
    if test(tool_schema(), text) {
        return Some(Kind::ToolSchema);
    }
    if tool_count_limit_from_error(text).is_some() {
        return Some(Kind::ToolCount);
    }
    if is_model_no_route(text) {
        return Some(Kind::ModelNoRoute);
    }
    status.map(|status| {
        if status >= 500.0 {
            Kind::Server
        } else {
            Kind::Refused
        }
    })
}

/// `engineFailureKind(text)`: the kind of a failure whose status is the one its words name.
pub fn engine_failure_kind_of(text: &str) -> Option<EngineFailureKind> {
    engine_failure_kind(text, http_status_of(text).map(f64::from))
}

/// The `status` option of [`engine_failure`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Status {
    /// Not given (`undefined`): the status is read from the words.
    #[default]
    FromText,
    /// `null`: there is none, whatever the words say.
    None,
    /// The status the caller knows. Any number: Claude Code's `api_error_status` is passed as it came.
    Code(f64),
}

/// The options of [`engine_failure`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FailureOptions<'a> {
    /// The kind the caller knows; none (`null` or `undefined`) reads it from the status and words.
    pub kind: Option<EngineFailureKind>,
    pub status: Status,
    /// When a usage limit resets, in epoch milliseconds. Zero and NaN are no reset, as none is.
    pub resets_at: Option<f64>,
    /// The zone a reset is said in; none says it in the host's.
    pub time_zone: Option<&'a str>,
}

/// `limitResetTime`: when a usage limit resets, in `time_zone` with its name, or in UTC when the
/// zone is not one. A moment no `Date` holds reads "Invalid Date".
pub fn limit_reset_time(epoch_ms: f64, time_zone: &str) -> String {
    reset_words(epoch_ms, time_zone).0
}

/// `engineFailure`: `text` in plain words naming `provider`, or none when it is no failure this
/// knows (the caller keeps the text). `host_zone` is the host's time zone (`hostTimeZone()`),
/// which only a usage limit with a reset and no zone of its own is said in.
pub fn engine_failure(
    provider: &str,
    text: &str,
    options: &FailureOptions<'_>,
    host_zone: &str,
) -> Option<Failure> {
    use EngineFailureKind as Kind;
    let http = match options.status {
        Status::FromText => http_status_of(text).map(f64::from),
        Status::None => None,
        Status::Code(code) => Some(code),
    };
    let what = options.kind.or_else(|| engine_failure_kind(text, http))?;
    let says = provider_reason(text).map(|reason| format!("{provider} says: \"{reason}\""));
    // `http ? …`: zero and NaN name no status.
    let code = http
        .filter(|http| *http != 0.0 && !http.is_nan())
        .map(|http| format!("HTTP {}", number_string(http)));
    let detail = |parts: &[&Option<String>]| {
        let said: Vec<&str> = parts
            .iter()
            .filter_map(|part| part.as_deref())
            .filter(|part| !part.is_empty())
            .collect();
        if said.is_empty() {
            String::new()
        } else {
            format!(" ({})", said.join("; "))
        }
    };
    let both = detail(&[&code, &says]);
    let message = match what {
        Kind::UsageLimit => {
            let mut values = params([
                ("provider", provider.into()),
                ("detail", detail(&[&says]).into()),
            ]);
            let resets_at = options.resets_at.filter(|at| *at != 0.0 && !at.is_nan());
            let Some(resets_at) = resets_at else {
                return Some(Failure {
                    message: chat_notice("chat.notice.usageLimit", Some(&values)),
                    text: Some(ServerText {
                        key: "chat.notice.usageLimit".to_owned(),
                        params: Some(values),
                    }),
                });
            };
            let asked = options.time_zone.unwrap_or(host_zone);
            let zone = if is_time_zone(asked) { asked } else { "UTC" };
            values.insert("resetsAt".to_owned(), number_value(resets_at));
            values.insert("timeZone".to_owned(), zone.into());
            values.insert(
                "resets".to_owned(),
                limit_reset_time(resets_at, asked).into(),
            );
            return Some(notice_failure(
                "chat.notice.usageLimitResets",
                Some(&values),
            ));
        }
        Kind::Credits => format!(
            "Your {provider} account is out of credits{}. Add credits with {provider}, then run it again.",
            detail(&[&says])
        ),
        Kind::RateLimit => {
            format!("{provider} hit a rate limit{both}. Wait a minute, then run it again.")
        }
        Kind::Overloaded => format!(
            "{provider} is overloaded right now{both}. This is usually temporary, so try again in a few minutes."
        ),
        Kind::Server => {
            format!("{provider} had a temporary server problem{both}. Try again in a few minutes.")
        }
        Kind::ToolSchema => {
            let tool = schema_tool_name()
                .find(text)
                .and_then(|found| found.get(1))
                .map_or_else(
                    || "one of this bot's tools".to_owned(),
                    |tool| format!("the \"{tool}\" tool"),
                );
            let problem = if test(schema_too_large(), text) {
                "is too large".to_owned()
            } else {
                format!("uses a form {provider} does not accept")
            };
            format!(
                "{provider} refused this turn as an invalid request because the input schema of {tool} {problem}, so nothing ran. Turn off the MCP server or app that tool comes from for this bot, or switch the bot to another AI."
            )
        }
        Kind::ToolCount => {
            return Some(match tool_count_limit_from_error(text) {
                None => notice_failure(
                    "chat.notice.toolCountUnknown",
                    Some(&params([("provider", provider.into())])),
                ),
                Some(limit) => notice_failure(
                    "chat.notice.toolCount",
                    Some(&params([
                        ("provider", provider.into()),
                        ("limit", limit.to_string().into()),
                    ])),
                ),
            });
        }
        Kind::ModelNoRoute => {
            let model = no_route_model().find(text).and_then(|found| found.get(1));
            return Some(match model {
                Some(model) => notice_failure(
                    "chat.notice.modelNoRoute",
                    Some(&params([
                        ("provider", provider.into()),
                        ("model", model.into()),
                    ])),
                ),
                None => notice_failure(
                    "chat.notice.modelNoRouteUnnamed",
                    Some(&params([("provider", provider.into())])),
                ),
            });
        }
        Kind::Refused => format!("{provider} stopped with an error{both}."),
    };
    Some(Failure::plain(message))
}

/// `engineFailureMessage`: the English of [`engine_failure`].
pub fn engine_failure_message(
    provider: &str,
    text: &str,
    options: &FailureOptions<'_>,
    host_zone: &str,
) -> Option<String> {
    engine_failure(provider, text, options, host_zone).map(|failure| failure.message)
}

/// `isErrorBody`: an Anthropic `{"type":"error",…}` or OpenAI `{"error":{…}}` body.
fn is_error_body(body: &str) -> bool {
    json_parse(body).is_some_and(|value| {
        value.get("type").and_then(Value::as_str) == Some("error")
            // `typeof value.error === "object" && value.error !== null`: an array is one too.
            || value
                .get("error")
                .is_some_and(|error| error.is_object() || error.is_array())
    })
}

/// `ErrorReplyFailure`: a reply that was only a provider's error body, as the failed turn it is.
#[derive(Debug, Clone, PartialEq)]
pub struct ErrorReplyFailure {
    pub failure: Failure,
    /// `quota`, `auth_required` or `rpc_error`.
    pub stop_reason: &'static str,
    /// The person's setup is needed (an account out of credits).
    pub setup: bool,
    /// `limit: "engine"`: a usage limit refused the turn.
    pub limit_engine: bool,
    /// When that limit resets, in epoch milliseconds, when the provider named a wait.
    pub limit_resets_at: Option<f64>,
}

impl ErrorReplyFailure {
    /// `{ message, text?, stopReason, setup?, limit?, limitResetsAt? }`.
    pub fn to_value(&self) -> Value {
        let mut out = match self.failure.to_value() {
            Value::Object(map) => map,
            _ => Obj::new(),
        };
        out.insert("stopReason".to_owned(), self.stop_reason.into());
        if self.setup {
            out.insert("setup".to_owned(), true.into());
        }
        if self.limit_engine {
            out.insert("limit".to_owned(), "engine".into());
        }
        if let Some(at) = self.limit_resets_at {
            out.insert("limitResetsAt".to_owned(), number_value(at));
        }
        Value::Object(out)
    }
}

/// `errorReplyFailure`: a reply that is only a provider's error body (omp's ACP mode posts
/// "429 {…} retry-after-ms=…" as message text and ends the turn), as the failed turn it is; none
/// for any other text. It reads by its words, as the same failure thrown would. A 429 whose wait
/// is longer than an engine retries on its own is a usage limit too, and the wait names its reset
/// from `now` (epoch milliseconds). `quiet_env` is the value of [`LIMIT_QUIET_ENV`].
pub fn error_reply_failure(
    provider: &str,
    text: &str,
    now: f64,
    time_zone: Option<&str>,
    quiet_env: Option<&str>,
    host_zone: &str,
) -> Option<ErrorReplyFailure> {
    let found = error_reply().find(trim(text))?;
    let body = found.get(2)?;
    if !is_error_body(body) {
        return None;
    }
    let status: f64 = found.get(1)?.parse().ok()?;
    let wait_ms: f64 = found
        .get(3)
        .map_or(Some(0.0), |digits| digits.parse().ok())?;
    let said = engine_failure_kind(body, Some(status));
    let kind = if said != Some(EngineFailureKind::Credits)
        && usage_limit_wait(Some(status), Some(wait_ms), quiet_env)
    {
        Some(EngineFailureKind::UsageLimit)
    } else {
        said
    };
    let limited = kind == Some(EngineFailureKind::UsageLimit);
    let resets_at = (limited && wait_ms > 0.0).then_some(now + wait_ms);
    let failure = engine_failure(
        provider,
        body,
        &FailureOptions {
            kind,
            status: Status::Code(status),
            resets_at,
            time_zone,
        },
        host_zone,
    )?;
    let credits = kind == Some(EngineFailureKind::Credits);
    Some(ErrorReplyFailure {
        failure,
        stop_reason: if credits {
            "auth_required"
        } else if limited {
            "quota"
        } else {
            "rpc_error"
        },
        setup: credits,
        limit_engine: limited,
        // `resetsAt ? …`: a reset at the epoch's first millisecond is none.
        limit_resets_at: resets_at.filter(|at| *at != 0.0 && !at.is_nan()),
    })
}

/// `plainFailure`: only an out-of-credits failure or a refused tool schema or tool count in plain
/// words; any other text stays as it is.
pub fn plain_failure(provider: &str, text: &str) -> Failure {
    use EngineFailureKind as Kind;
    let kind = engine_failure_kind_of(text);
    let worded = matches!(
        kind,
        Some(Kind::Credits | Kind::ToolSchema | Kind::ToolCount)
    )
    .then(|| {
        let options = FailureOptions {
            kind,
            ..FailureOptions::default()
        };
        // No reset is given, so no zone is read.
        engine_failure(provider, text, &options, "UTC")
    })
    .flatten();
    worded.unwrap_or_else(|| Failure::plain(text))
}

/// `plainFailureMessage`: the English of [`plain_failure`].
pub fn plain_failure_message(provider: &str, text: &str) -> String {
    plain_failure(provider, text).message
}

/// `stopFailure`: ACP protocol v1's stop reasons that explain why a turn ended early, in words;
/// none for no reason.
pub fn stop_failure(stop_reason: Option<&str>, provider: Option<&str>) -> Option<Failure> {
    let reason = trim(stop_reason?);
    if reason.is_empty() {
        return None;
    }
    let name = provider.map(trim).filter(|name| !name.is_empty());
    let named = |key: &str, generic: &str| match name {
        Some(name) => notice_failure(
            key,
            Some(&params([
                ("provider", name.into()),
                ("reason", reason.into()),
            ])),
        ),
        None => notice_failure(generic, Some(&params([("reason", reason.into())]))),
    };
    Some(match reason {
        "refusal" => named(
            "chat.notice.stop.refusal",
            "chat.notice.stop.refusalGeneric",
        ),
        "max_tokens" => named(
            "chat.notice.stop.maxTokens",
            "chat.notice.stop.maxTokensGeneric",
        ),
        "max_turn_requests" => notice_failure(
            "chat.notice.stop.maxRequests",
            Some(&params([("reason", reason.into())])),
        ),
        // A bare provider token is never the whole message, and stays in it so its class still reads.
        _ if test(stop_token(), reason) => Failure::plain(format!(
            "The engine stopped without saying why (stop reason: {reason})."
        )),
        _ => Failure::plain(reason),
    })
}

/// `stopCause`: a failed turn's stop reason as its cause.
pub fn stop_cause(stop_reason: Option<&str>, provider: Option<&str>) -> Option<String> {
    stop_failure(stop_reason, provider).map(|failure| failure.message)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::recorded_errors::{Recorded, absent, opt_f64, opt_str};

    fn kind_value(kind: Option<EngineFailureKind>) -> Value {
        kind.map_or(Value::Null, |kind| kind.as_str().into())
    }

    fn failure_value(failure: Option<Failure>) -> Value {
        failure.map_or(Value::Null, |failure| failure.to_value())
    }

    /// The options object of a recorded `engineFailure` call.
    fn options(value: &Value) -> FailureOptions<'_> {
        FailureOptions {
            kind: value
                .get("kind")
                .and_then(Value::as_str)
                .and_then(EngineFailureKind::from_name),
            status: match value.get("status") {
                None => Status::FromText,
                Some(status) if absent(status) => Status::FromText,
                Some(Value::Null) => Status::None,
                Some(status) => Status::Code(status.as_f64().unwrap()),
            },
            resets_at: value.get("resetsAt").and_then(opt_f64),
            time_zone: value.get("timeZone").and_then(opt_str),
        }
    }

    pub(crate) fn replay(data: &Recorded) {
        let zone = data.host_zone();
        assert_eq!(
            DEFAULT_LIMIT_QUIET_MS,
            data.constants()["DEFAULT_LIMIT_QUIET_MS"].as_f64().unwrap()
        );
        let none = FailureOptions::default();

        data.by_text("httpStatusOf", |text| {
            http_status_of(text).map_or(Value::Null, Value::from)
        });
        data.by_text("providerReason", |text| {
            provider_reason(text).map_or(Value::Null, Value::from)
        });
        data.by_text("engineFailureKind", |text| {
            kind_value(engine_failure_kind_of(text))
        });
        data.by_text("toolCountLimitFromError", |text| {
            tool_count_limit_from_error(text).map_or(Value::Null, Value::from)
        });
        data.by_base_text("engineFailureClaude", |text| {
            failure_value(engine_failure("Claude", text, &none, zone))
        });
        data.by_base_text("engineFailureMessageGrok", |text| {
            engine_failure_message("Grok", text, &none, zone).map_or(Value::Null, Value::from)
        });
        data.by_base_text("plainFailure", |text| {
            let failure = plain_failure("OpenCode", text);
            // An answer that is only the text asked about is recorded as an echo of it.
            if failure.text.is_none() && failure.message == text {
                text.into()
            } else {
                failure.to_value()
            }
        });
        let odd = data.section("cases", "errorReplyFailure").last().unwrap()["args"][0]
            .as_str()
            .unwrap()
            .to_owned();
        data.by_base_text("plainFailureMessage", |text| {
            plain_failure_message(&odd, text).into()
        });
        let now = data.now();
        data.by_base_text("errorReplyFailure", |text| {
            error_reply_failure("Kimi", text, now, Some("Asia/Seoul"), None, zone)
                .map_or(Value::Null, |failure| failure.to_value())
        });
        data.matrix("engineFailureKindWithStatus", |text, status| {
            kind_value(engine_failure_kind(text, status.as_f64()))
        });

        data.cases("limitQuietMs", |args| {
            Some(limit_quiet_ms(opt_str(&args[0])).into())
        });
        data.cases("usageLimitWait", |args| {
            Some(usage_limit_wait(opt_f64(&args[1]), opt_f64(&args[2]), opt_str(&args[0])).into())
        });
        for name in [
            "engineFailureByKind",
            "engineFailureByStatus",
            "engineFailureKindAndStatus",
            "engineFailureResets",
        ] {
            data.cases(name, |args| {
                let given = args.get(2).filter(|given| !absent(given));
                let options = given.map_or(none, options);
                Some(failure_value(engine_failure(
                    args[0].as_str().unwrap(),
                    args[1].as_str().unwrap(),
                    &options,
                    zone,
                )))
            });
        }
        data.cases("limitResetTime", |args| {
            Some(
                limit_reset_time(args[0].as_f64().unwrap(), opt_str(&args[1]).unwrap_or(zone))
                    .into(),
            )
        });
        data.cases("errorReplyFailure", |args| {
            Some(
                error_reply_failure(
                    args[0].as_str().unwrap(),
                    args[1].as_str().unwrap(),
                    args[2].as_f64().unwrap(),
                    opt_str(&args[3]),
                    None,
                    zone,
                )
                .map_or(Value::Null, |failure| failure.to_value()),
            )
        });
        data.cases("errorReplyFailureQuiet", |args| {
            Some(
                error_reply_failure(
                    args[1].as_str().unwrap(),
                    args[2].as_str().unwrap(),
                    args[3].as_f64().unwrap(),
                    opt_str(&args[4]),
                    opt_str(&args[0]),
                    zone,
                )
                .map_or(Value::Null, |failure| failure.to_value()),
            )
        });
        data.cases("stopFailure", |args| {
            stop_failure(opt_str(&args[0]), opt_str(&args[1])).map(|failure| failure.to_value())
        });
        data.cases("stopCause", |args| {
            stop_cause(opt_str(&args[0]), opt_str(&args[1])).map(Value::from)
        });
    }
}
