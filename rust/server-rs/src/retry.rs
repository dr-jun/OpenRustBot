//! Which failures of a turn are worth another try, and after how long (`server/drivers/retry.ts`,
//! with `isProviderSafetyBlock` of `shared/provider-safety.ts`).
//!
//! # What kinds there are
//!
//! A failure is read from its words into a [`Classification`]: a [`Reason`], and whether it is
//! transient.
//!
//! | Reason | Transient | Read from |
//! | --- | --- | --- |
//! | `provider_safety` | no | the provider's own safety block, before anything else |
//! | `interrupted` | no | a CLI a signal ended (a negative exit code), or the words of a stop |
//! | `auth`, `quota`, `unknown_model`, `invalid_request`, `not_found`, `unknown` | no | the terminal patterns, in that order |
//! | `rate_limited`, `timeout`, `server_error`, `overloaded` | yes | a named HTTP status (429, 408, an OpenAI 409, a later 5xx) |
//! | `invalid_request` | no | any other named 4xx |
//! | `rate_limited`, `overloaded`, `server_error`, `connection_reset`, `timeout` | yes | the transient patterns, in that order |
//! | `terminal_exit` | no | a CLI exit whose words say nothing known |
//! | `unknown` | no | any other words |
//!
//! # What is tried again
//!
//! Only [`may_resend_turn`] says a turn is sent again: always when the engine ended before it took
//! the turn; otherwise only for a transient failure of a CLI that exited non-zero before any text
//! streamed or any model call answered, and at most [`RETRY_MAX_ATTEMPTS`]` - 1` times (attempts 0
//! and 1). The wait before retry N (0-based) is [`compute_backoff`]: 1 s, 3 s, 8 s, each within a
//! quarter either way by the random number given. [`interruptible_delay`] is that wait, ended at
//! once by a stop.
//!
//! The clock and the random source are arguments: nothing here reads either.

use std::future::Future;
use std::time::Duration;

use crate::js::trim;
use crate::js_text::{Found, Pattern, is_space, pattern, round, test, units};

/// `RETRY_MAX_ATTEMPTS`.
pub const RETRY_MAX_ATTEMPTS: i64 = 3;

/// `BACKOFF_BASE_MS`: the wait before retry N, in milliseconds.
pub const BACKOFF_BASE_MS: [f64; 3] = [1_000.0, 3_000.0, 8_000.0];

/// `TransientReason | TerminalReason`, as far as [`classify_error`] gives one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    RateLimited,
    Overloaded,
    ServerError,
    ConnectionReset,
    Timeout,
    Auth,
    Quota,
    UnknownModel,
    InvalidRequest,
    NotFound,
    ProviderSafety,
    TerminalExit,
    Interrupted,
    Unknown,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::Overloaded => "overloaded",
            Self::ServerError => "server_error",
            Self::ConnectionReset => "connection_reset",
            Self::Timeout => "timeout",
            Self::Auth => "auth",
            Self::Quota => "quota",
            Self::UnknownModel => "unknown_model",
            Self::InvalidRequest => "invalid_request",
            Self::NotFound => "not_found",
            Self::ProviderSafety => "provider_safety",
            Self::TerminalExit => "terminal_exit",
            Self::Interrupted => "interrupted",
            Self::Unknown => "unknown",
        }
    }
}

/// `ErrorClassification`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classification {
    pub transient: bool,
    pub reason: Reason,
}

const fn transient(reason: Reason) -> Classification {
    Classification {
        transient: true,
        reason,
    }
}

const fn terminal(reason: Reason) -> Classification {
    Classification {
        transient: false,
        reason,
    }
}

/// `FailureInput`: what failed, as its driver holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureInput<'a> {
    /// `null`.
    None,
    /// An `Error`: its message, and `String(error.cause)` when it has a cause that is truthy.
    Error {
        message: &'a str,
        cause: Option<&'a str>,
    },
    /// A CLI that exited: its code (none for one a signal ended without a code) and what it wrote
    /// to stderr.
    Exit {
        exit_code: Option<i32>,
        stderr: Option<&'a str>,
    },
    /// `{ text }`: a failure already in words.
    Text(&'a str),
}

pattern!(
    usage_limit,
    r"\busage limit\b|\bhit your (?:(?!rate\b)[\w'’-]+ ){0,3}(?:limit|budget)\b|\b(?:weekly|daily|monthly|subscription|usage|session|5-hour) limit reached\b|\bout of (?:usage(?: credits)?|extra usage|credits)\b",
    true
);
pattern!(
    model_no_route,
    r"\bunsupported package for\b|\bprovider\.no-route\b",
    true
);

/// `USAGE_LIMIT.test(text)`: a subscription's usage running out, terminal even when phrased as a
/// rate limit ("You've hit your weekly limit · resets …", "You're out of extra usage").
pub fn is_usage_limit(text: &str) -> bool {
    test(usage_limit(), text)
}

/// `MODEL_NO_ROUTE.test(text)`: an engine that cannot run the model it was given, whatever the
/// turn ("Unsupported package for <provider>/<model>", `provider.no-route`).
pub fn is_model_no_route(text: &str) -> bool {
    test(model_no_route(), text)
}

pattern!(
    safety_block,
    r"\bblocked by (?:our|the provider['’]s) safety systems\b|\bsafety monitoring\b.{0,100}\b(?:paused|ended|blocked)\b|\b(?:safety_check_failed|safety_policy_violation)\b",
    true
);

/// `isProviderSafetyBlock`: the provider's own wording of a safety block, not talk about safety.
pub fn is_provider_safety_block(message: &str) -> bool {
    test(safety_block(), &units(message))
}

pattern!(
    auth,
    r"\b(?:40[13]|unauthorized|forbidden|invalid api key|missing bearer|authentication required|not logged in|logged out)\b",
    true
);
pattern!(
    quota,
    r"\b402\b|\bquota\b|\bbilling\b|\bsubscription\b",
    true
);
pattern!(
    unknown_model,
    r"\bmodel not found\b|\bunknown model\b|\bdoes not exist for model\b|\bunsupported model\b",
    true
);
pattern!(
    model_no_route_plain,
    r"\bcan't use (?:the|this bot's) model\b",
    true
);
pattern!(
    invalid_request,
    r"\b400\b|\b422\b|\binvalid request\b|\bmalformed\b",
    true
);
pattern!(
    not_found,
    r"\b404\b|\bno such thread\b|\bthread gone\b",
    true
);
pattern!(interrupted, r"\b(?:interrupted|cancelled by user)\b", true);
pattern!(certificate, r"\bcertificate[ _]verify[ _]failed\b", true);

pattern!(
    rate_limited,
    r"\b(?:429|rate.?limit|too many requests)\b",
    true
);
pattern!(overloaded, r"\boverloaded\b|\bcapacity\b", true);
pattern!(
    server_error,
    r"\b5\d{2}\b|\binternal server error\b|\binternal service failure\b|\bServiceUnavailableError\b|\bbad gateway\b|\bservice unavailable\b",
    true
);
pattern!(
    routing_discovery,
    r"\bworkspace routing discovery (?:failed|timed out)\b",
    true
);
pattern!(
    connection_reset,
    r"\b(?:econnreset|econnrefused|epipe|etimedout|eai_again|unexpected_eof_while_reading|connection reset|connection refused|socket hang up|network error|fetch failed)\b",
    true
);
pattern!(timeout, r"\btimeout(ed)?\b|\btimed? out\b", true);

/// `TERMINAL_PATTERNS`: every one of these is read before the transient 429.
fn terminal_patterns() -> [(&'static Pattern, Reason); 10] {
    [
        (auth(), Reason::Auth),
        (usage_limit(), Reason::Quota),
        (quota(), Reason::Quota),
        (unknown_model(), Reason::UnknownModel),
        (model_no_route(), Reason::UnknownModel),
        (model_no_route_plain(), Reason::UnknownModel),
        (invalid_request(), Reason::InvalidRequest),
        (not_found(), Reason::NotFound),
        // A turn the user stopped must never come back as an auto-retry.
        (interrupted(), Reason::Interrupted),
        (certificate(), Reason::Unknown),
    ]
}

/// `TRANSIENT_PATTERNS`.
fn transient_patterns() -> [(&'static Pattern, Reason); 6] {
    [
        (rate_limited(), Reason::RateLimited),
        (overloaded(), Reason::Overloaded),
        (server_error(), Reason::ServerError),
        (routing_discovery(), Reason::ServerError),
        (connection_reset(), Reason::ConnectionReset),
        (timeout(), Reason::Timeout),
    ]
}

fn message_of(err: &FailureInput<'_>) -> String {
    match *err {
        FailureInput::None => String::new(),
        FailureInput::Error { message, cause } => match cause {
            Some(cause) => format!("{message} {cause}"),
            None => message.to_owned(),
        },
        FailureInput::Text(text) => text.to_owned(),
        FailureInput::Exit { stderr, .. } => trim(&format!("{} ", stderr.unwrap_or(""))).to_owned(),
    }
}

// The three status-carrying forms the drivers' errors use: Grok Build's "(status 409 …)", the chat
// drivers' "xAI HTTP 409: …" and Claude Code's "API Error: 409 …". A bare number is not a status.
pattern!(
    http_status,
    r"\(status (\d{3})\b[^)]*\)|\bHTTP (\d{3})\b|\bAPI Error:? (\d{3})\b",
    true
);

fn status_of(found: &Found<'_>) -> u32 {
    (1..=3)
        .find_map(|group| found.get(group))
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(0)
}

fn newline_from(text: &str, from: usize) -> Option<usize> {
    text.get(from..)?.find('\n').map(|at| from + at)
}

/// Whether a later status opens its own report: right after a cause marker ("Error: ", one word
/// at most between), or at the start of a line no status came before on (a provider's name may
/// stand before it). A status quoted mid-clause ("proxy said HTTP 409") stays nested.
fn opens_own_report(
    text: &str,
    match_start: usize,
    gap_start: usize,
    line_start: usize,
    line_has_match: bool,
) -> bool {
    const CAUSE: &str = "Error: ";
    let gap = &text[gap_start..match_start];
    if let Some(cause_at) = gap.rfind(CAUSE) {
        // /^[\w-]*\s*$/
        let after = gap[cause_at + CAUSE.len()..]
            .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if after.chars().all(is_space) {
            return true;
        }
    }
    if line_has_match {
        return false;
    }
    // /^[A-Za-z][\w.-]*$/
    let prefix = trim(&text[line_start..match_start]);
    let mut chars = prefix.chars();
    match chars.next() {
        None => true,
        Some(first) => {
            first.is_ascii_alphabetic()
                && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        }
    }
}

/// The transient verdict a status carries on its own, if any. A 5xx whose report says overloaded
/// keeps that reason; the report is the status form, the rest of its line and the line after.
fn transient_status_verdict(status: u32, open_ai: bool, body: &str) -> Option<Classification> {
    match status {
        429 => Some(transient(Reason::RateLimited)),
        408 => Some(transient(Reason::Timeout)),
        409 if open_ai => Some(transient(Reason::ServerError)),
        500..=599 => Some(transient(if test(overloaded(), body) {
            Reason::Overloaded
        } else {
            Reason::ServerError
        })),
        _ => None,
    }
}

/// A failure that names its HTTP status is decided by the status, not by numbers in its body: a
/// 409 whose body says "max 500 tokens" is a request the provider will refuse again. 429 is a rate
/// limit and 408 a timeout; a 5xx is left to the body patterns; any other 4xx is terminal, except
/// a 409 from OpenAI, and except when a later clause reports a transient failure of its own.
fn http_status_verdict(text: &str, open_ai: bool) -> Option<Classification> {
    let re = http_status();
    let first = re.find(text)?;
    let status = status_of(&first);
    if let Some(verdict) = match status {
        429 | 408 => transient_status_verdict(status, open_ai, ""),
        409 if open_ai => transient_status_verdict(status, open_ai, ""),
        _ => None,
    } {
        return Some(verdict);
    }
    if !(400..500).contains(&status) {
        return None;
    }
    let mut prev_end = first.end();
    let mut line_start = text[..first.start()].rfind('\n').map_or(0, |at| at + 1);
    let mut line_has_match = true;
    let mut next_newline = newline_from(text, prev_end);
    while let Some(found) = re.find_from(text, prev_end) {
        if next_newline.is_some_and(|at| at < prev_end) {
            next_newline = newline_from(text, prev_end);
        }
        while let Some(at) = next_newline.filter(|at| *at < found.start()) {
            line_start = at + 1;
            line_has_match = false;
            next_newline = newline_from(text, line_start);
        }
        if opens_own_report(text, found.start(), prev_end, line_start, line_has_match) {
            let line_end = newline_from(text, found.end());
            let next_line_end = line_end.and_then(|at| newline_from(text, at + 1));
            let body = &text[found.start()..next_line_end.unwrap_or(text.len())];
            if let Some(verdict) = transient_status_verdict(status_of(&found), open_ai, body) {
                return Some(verdict);
            }
        }
        prev_end = found.end();
        line_has_match = true;
    }
    Some(terminal(Reason::InvalidRequest))
}

/// `classifyError`: what a failure is, and whether it may pass by itself. `open_ai` says the
/// endpoint is OpenAI's, whose 409 its own SDK retries.
///
/// A CLI's non-zero exit with no known words is terminal (`terminal_exit`): the CLI already
/// reported its own failure. A CLI a signal ended (a negative code) is never retried.
pub fn classify_error(err: &FailureInput<'_>, open_ai: bool) -> Classification {
    let text = message_of(err);
    // A surrounding HTTP 5xx/429 must not replay a provider safety block.
    if is_provider_safety_block(&text) {
        return terminal(Reason::ProviderSafety);
    }
    let exited = if let FailureInput::Exit { exit_code, .. } = *err {
        if exit_code.is_some_and(|code| code < 0) {
            return terminal(Reason::Interrupted);
        }
        true
    } else {
        false
    };
    if let Some((_, reason)) = terminal_patterns()
        .into_iter()
        .find(|(pattern, _)| test(pattern, &text))
    {
        return terminal(reason);
    }
    if let Some(verdict) = http_status_verdict(&text, open_ai) {
        return verdict;
    }
    if let Some((_, reason)) = transient_patterns()
        .into_iter()
        .find(|(pattern, _)| test(pattern, &text))
    {
        return transient(reason);
    }
    terminal(if exited {
        Reason::TerminalExit
    } else {
        Reason::Unknown
    })
}

/// What [`may_resend_turn`] asks of a turn whose CLI exited before its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitedTurn {
    /// The launch ended before it took the prompt.
    pub ended_before_turn: bool,
    pub exit_code: Option<i32>,
    /// [`Classification::transient`] of the exit.
    pub transient: bool,
    /// Text streamed.
    pub streamed: bool,
    /// A model call answered.
    pub answered: bool,
    /// Retries so far.
    pub attempt: i64,
}

/// `mayResendTurn`: only work the provider never did is resent. Once a call answered, the
/// subscription has paid for it and the CLI already retried its own API calls.
pub fn may_resend_turn(turn: &ExitedTurn) -> bool {
    if turn.ended_before_turn {
        return true;
    }
    turn.exit_code != Some(0)
        && turn.transient
        && !turn.streamed
        && !turn.answered
        && turn.attempt < RETRY_MAX_ATTEMPTS - 1
}

/// `computeBackoff`: the wait before retry `attempt` (0-based, held to the schedule's ends), in
/// milliseconds: the base less a quarter, plus `random` (in `[0, 1)`) of half the base.
pub fn compute_backoff(attempt: i64, random: f64) -> u64 {
    let base = BACKOFF_BASE_MS[attempt.clamp(0, BACKOFF_BASE_MS.len() as i64 - 1) as usize];
    let jitter = base * 0.25;
    round(base - jitter + random * jitter * 2.0) as u64
}

/// How an [`interruptible_delay`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    Elapsed,
    Cancelled,
}

impl Waited {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Elapsed => "elapsed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// `interruptibleDelay`: waits `ms` (at least one), or until `cancelled` completes, whichever is
/// first; a stop that came before the wait began ends it at once. `cancelled` stands for both the
/// original's abort signal and its `cancel()`.
///
/// Not compared with the original by a recording (it is a timer); the tests below hold it to the
/// six outcomes `scripts/record-errors.mjs` records. Not ported: Node's timer runs a wait longer
/// than 2,147,483,647 ms as one of 1 ms, and this waits the time asked.
pub async fn interruptible_delay(ms: u64, cancelled: impl Future<Output = ()>) -> Waited {
    tokio::select! {
        biased;
        () = cancelled => Waited::Cancelled,
        () = tokio::time::sleep(Duration::from_millis(ms.max(1))) => Waited::Elapsed,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::recorded_errors::{Recorded, absent, opt_str};
    use serde_json::Value;

    fn said(verdict: Classification) -> String {
        format!(
            "{}:{}",
            if verdict.transient {
                "transient"
            } else {
                "terminal"
            },
            verdict.reason.as_str()
        )
    }

    pub(crate) fn replay(data: &Recorded) {
        let c = data.constants();
        assert_eq!(
            RETRY_MAX_ATTEMPTS,
            c["RETRY_MAX_ATTEMPTS"].as_i64().unwrap()
        );
        assert_eq!(
            BACKOFF_BASE_MS.to_vec(),
            c["BACKOFF_BASE_MS"]
                .as_array()
                .unwrap()
                .iter()
                .map(|ms| ms.as_f64().unwrap())
                .collect::<Vec<_>>()
        );

        data.by_text("usageLimit", |text| Value::Bool(is_usage_limit(text)));
        data.by_text("modelNoRoute", |text| Value::Bool(is_model_no_route(text)));
        data.by_text("isProviderSafetyBlock", |text| {
            Value::Bool(is_provider_safety_block(text))
        });
        data.by_text("classifyText", |text| {
            said(classify_error(&FailureInput::Text(text), false)).into()
        });
        data.by_base_text("classifyTextOpenAi", |text| {
            said(classify_error(&FailureInput::Text(text), true)).into()
        });
        fn exit(text: &str) -> FailureInput<'_> {
            FailureInput::Exit {
                exit_code: Some(1),
                stderr: Some(text),
            }
        }
        data.by_text("classifyExit", |text| {
            said(classify_error(&exit(text), false)).into()
        });
        data.by_base_text("classifyExitOpenAi", |text| {
            said(classify_error(&exit(text), true)).into()
        });

        data.cases("classifyError", |args| {
            let open_ai = args.get(1).is_some_and(|o| o["openAi"] == Value::Bool(true));
            let input = match &args[0] {
                Value::Null => FailureInput::None,
                err if err.get("text").is_some() => FailureInput::Text(err["text"].as_str().unwrap()),
                err => FailureInput::Exit {
                    exit_code: err["exitCode"].as_i64().map(|code| code as i32),
                    stderr: opt_str(&err["stderr"]),
                },
            };
            let verdict = classify_error(&input, open_ai);
            Some(serde_json::json!({ "transient": verdict.transient, "reason": verdict.reason.as_str() }))
        });
        data.cases("classifyErrorThrown", |args| {
            // `err.cause ? …`: an empty cause is no cause.
            let cause = opt_str(&args[1]).filter(|cause| !cause.is_empty() && !absent(&args[1]));
            let input = FailureInput::Error {
                message: args[0].as_str().unwrap(),
                cause,
            };
            Some(said(classify_error(&input, args[2].as_bool().unwrap())).into())
        });
        data.cases("mayResendTurn", |args| {
            let turn = &args[0];
            Some(Value::Bool(may_resend_turn(&ExitedTurn {
                ended_before_turn: turn["endedBeforeTurn"].as_bool().unwrap(),
                exit_code: turn["exitCode"].as_i64().map(|code| code as i32),
                transient: turn["transient"].as_bool().unwrap(),
                streamed: turn["streamed"].as_bool().unwrap(),
                answered: turn["answered"].as_bool().unwrap(),
                attempt: turn["attempt"].as_i64().unwrap(),
            })))
        });
        data.cases("computeBackoff", |args| {
            Some(
                compute_backoff(args[0].as_f64().unwrap() as i64, args[1].as_f64().unwrap()).into(),
            )
        });

        // The six waits the recording made of the original's timer, by what was done to each.
        let clock = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a runtime");
        data.cases("interruptibleDelay", |args| {
            let ms = args[0].as_f64().unwrap().max(0.0) as u64;
            // A wait the recording left alone was at most 20 ms; one it stopped was 60 s.
            let waited = clock.block_on(async {
                match args[1].as_str().unwrap() {
                    "aborted before" => interruptible_delay(ms, std::future::ready(())).await,
                    "aborted during" | "cancelled by hand" => {
                        interruptible_delay(ms, tokio::time::sleep(Duration::from_millis(5))).await
                    }
                    "left alone" => interruptible_delay(ms, std::future::pending()).await,
                    other => panic!("an unknown wait: {other}"),
                }
            });
            Some(waited.as_str().into())
        });
    }
}
