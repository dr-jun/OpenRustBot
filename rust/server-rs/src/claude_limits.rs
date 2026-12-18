//! What Claude Code's own failure frames mean (`server/drivers/claude-limits.ts`), with their
//! neighbours the Claude driver reads in the same breath: `claudeResultError` of
//! `server/drivers/claude.ts`, and `claudeAuthFailure` and `claudeOAuthExpired` of
//! `server/drivers/claude-auth-recovery.ts`.
//!
//! # What kinds there are
//!
//! An api-error frame (`is_api_error_message: true`, or an `error` that is a string) is read in
//! the driver's order:
//!
//! 1. [`claude_auth_failure`]: signed out. The turn needs the person's setup.
//! 2. [`claude_usage_limit`]: a usage limit, whatever else the frame says. What refuses is a
//!    [`ClaudeLimit`] ([`claude_limit_refusal`], from the CLI's `rate_limit_info`), and
//!    [`claude_limit_facts`] says how far it reaches:
//!    - `credits`: this model runs on extra usage and those credits are used up; other models work.
//!    - `model`: one model family's weekly window (`seven_day_opus`, `seven_day_sonnet`, …).
//!    - `engine`: a window every model shares; only this one holds the whole engine until its
//!      reset ([`claude_engine_reset`]).
//!
//!    [`claude_limit_error`] words it: with the reset when Claude named one that is still ahead,
//!    else with what Claude said, else bare.
//! 3. [`claude_version_too_old`]: the installed CLI is older than the model.
//! 4. [`claude_api_error`]: any other, by the frame's `error` kind (`billing_error`, `overloaded`,
//!    `server_error`, `rate_limit`) or its status and words ([`crate::engine_errors`]); what is
//!    none of these keeps Claude's own words.
//!
//! An error `result` is [`claude_result_error`]. Nothing here decides a retry: see
//! [`crate::retry`].
//!
//! The clock and the time zone are arguments.
//!
//! Not ported: `withBedrockCredentialError` and `bedrockResultError`
//! (`server/drivers/claude-bedrock-aws.ts`), which the driver wraps `claude_api_error` and
//! `claude_result_error` in for a Bedrock account, and `claudeAuthRecovery`, which holds a turn's
//! events back until its first model activity.

use serde_json::Value;

use crate::engine_errors::{EngineFailureKind, FailureOptions, Status, engine_failure};
use crate::js::{Obj, trim, truthy};
use crate::js_text::{is_space, number_value, pattern, reset_words, test, to_string, units};
use crate::notices::{Failure, ServerText, chat_notice, params};
use crate::redact::redact_secrets_in_text;
use crate::retry::{FailureInput, Reason, classify_error, is_usage_limit};

/// `ClaudeLimit`: the window refusing an account.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClaudeLimit {
    /// The CLI's `rateLimitType`: `five_hour`, `seven_day`, `seven_day_opus`, `seven_day_sonnet`,
    /// `seven_day_overage_included` or `overage`.
    pub window: Option<String>,
    /// When it resets, in epoch seconds.
    pub resets_at: Option<f64>,
    /// The plan still had room: this model runs on extra usage and its credits are used up, so
    /// `resets_at` is the billing period's reset and other models on the account keep working.
    pub credits: bool,
}

impl ClaudeLimit {
    /// `{ window, resetsAt, credits? }`.
    pub fn to_value(&self) -> Value {
        let mut out = Obj::new();
        out.insert(
            "window".to_owned(),
            self.window.clone().map_or(Value::Null, Value::String),
        );
        out.insert(
            "resetsAt".to_owned(),
            self.resets_at.map_or(Value::Null, number_value),
        );
        if self.credits {
            out.insert("credits".to_owned(), true.into());
        }
        Value::Object(out)
    }
}

/// `claudeLimitRefusal`: the window refusing this account per the CLI's `rate_limit_info`
/// (`status`: "allowed", "allowed_warning", "rejected"), or none. A rejected window with extra
/// usage in use still runs the turn on credits.
pub fn claude_limit_refusal(info: &Value) -> Option<ClaudeLimit> {
    let text = |key: &str| info.get(key).and_then(Value::as_str);
    if text("status") != Some("rejected") || info.get("isUsingOverage") == Some(&Value::Bool(true))
    {
        return None;
    }
    Some(ClaudeLimit {
        window: text("rateLimitType").map(str::to_owned),
        resets_at: info
            .get("resetsAt")
            .and_then(Value::as_f64)
            .filter(|at| at.is_finite() && *at > 0.0),
        credits: text("errorCode") == Some("credits_required")
            || text("overageDisabledReason") == Some("out_of_credits"),
    })
}

/// Whether a frame is one of the CLI's api-error frames.
fn is_api_error_frame(frame: &Value) -> bool {
    frame.get("is_api_error_message") == Some(&Value::Bool(true))
        || frame.get("error").is_some_and(Value::is_string)
}

/// `claudeUsageLimit`: the CLI's api-error frame for a usage-limit refusal:
/// `api_error: "usage_limit_reached"`, the words ("You've hit your weekly limit · resets …"), or
/// an earlier refusing `rate_limit_event` (`refused`). It outranks whatever else the frame says.
pub fn claude_usage_limit(frame: &Value, text: &str, refused: bool) -> bool {
    is_api_error_frame(frame)
        && (refused
            || frame.get("api_error").and_then(Value::as_str) == Some("usage_limit_reached")
            || is_usage_limit(text))
}

// A weekly window for one model family (seven_day_opus, seven_day_sonnet…), not the overage windows.
pattern!(
    model_window_pattern,
    r"^seven_day_(?!overage)[a-z]+$",
    false
);

fn model_window(limit: Option<&ClaudeLimit>) -> bool {
    test(
        model_window_pattern(),
        limit
            .and_then(|limit| limit.window.as_deref())
            .unwrap_or(""),
    )
}

/// `limit?.resetsAt` as a condition: a reset that is neither zero nor NaN.
fn reset_of(limit: Option<&ClaudeLimit>) -> Option<f64> {
    limit?.resets_at.filter(|at| *at != 0.0 && !at.is_nan())
}

/// `claudeEngineReset`: the reset to hold the whole engine until, in epoch milliseconds
/// (`limitResetsAt`): only a window every model shares refuses the account, so a credits refusal
/// or one model's weekly window leaves the engine free for its other models.
pub fn claude_engine_reset(limit: Option<&ClaudeLimit>) -> Option<f64> {
    let at = reset_of(limit)?;
    (!limit.is_some_and(|limit| limit.credits) && !model_window(limit)).then_some(at * 1000.0)
}

/// How far a usage limit reaches (the runtime error's `limit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitScope {
    Engine,
    Model,
    Credits,
}

impl LimitScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Engine => "engine",
            Self::Model => "model",
            Self::Credits => "credits",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Engine, Self::Model, Self::Credits]
            .into_iter()
            .find(|scope| scope.as_str() == name)
    }
}

/// The runtime error's facts for a usage limit: `{ limit, limitResetsAt? }`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LimitFacts {
    pub limit: LimitScope,
    /// Epoch milliseconds.
    pub limit_resets_at: Option<f64>,
}

impl LimitFacts {
    pub fn to_value(&self) -> Value {
        let mut out = params([("limit", self.limit.as_str().into())]);
        if let Some(at) = self.limit_resets_at {
            out.insert("limitResetsAt".to_owned(), number_value(at));
        }
        Value::Object(out)
    }
}

/// `claudeLimitFacts`: what a usage limit refuses, and when that resets when Claude said. A
/// model's own window resets that model alone; extra usage credits name only the billing period's
/// end, which is no countdown.
pub fn claude_limit_facts(limit: Option<&ClaudeLimit>) -> LimitFacts {
    if limit.is_some_and(|limit| limit.credits) {
        return LimitFacts {
            limit: LimitScope::Credits,
            limit_resets_at: None,
        };
    }
    if model_window(limit) {
        return LimitFacts {
            limit: LimitScope::Model,
            limit_resets_at: reset_of(limit).map(|at| at * 1000.0),
        };
    }
    LimitFacts {
        limit: LimitScope::Engine,
        limit_resets_at: claude_engine_reset(limit),
    }
}

/// `CLAUDE_LIMIT_NAMES`: a window's name, as a piece of the catalog.
fn limit_name(window: Option<&str>) -> &'static str {
    match window {
        Some("five_hour") => "chat.notice.part.fiveHourLimit",
        Some("seven_day") => "chat.notice.part.weeklyLimit",
        Some("seven_day_opus") => "chat.notice.part.weeklyOpusLimit",
        Some("seven_day_sonnet") => "chat.notice.part.weeklySonnetLimit",
        _ => "chat.notice.part.usageLimit",
    }
}

/// `claudeLimitError`: a usage limit in words. `limit` and `meanwhile` name `chat.notice.part.*`
/// keys and `resetsAt` is a moment in `timeZone`: the client words both. `said` is Claude's own
/// line, quoted when no reset is ahead of `now` (epoch milliseconds).
///
/// A zone that is not one says the reset in UTC, and then the failure carries no key.
pub fn claude_limit_error(
    limit: Option<&ClaudeLimit>,
    said: Option<&str>,
    now: f64,
    time_zone: &str,
) -> Failure {
    // `coded(key, params, shown)`: the English from the words, the key with the pieces' keys.
    let coded = |key: &str, keyed: Option<Obj>, shown: Option<&Obj>| Failure {
        message: chat_notice(key, shown),
        text: Some(ServerText {
            key: key.to_owned(),
            params: keyed,
        }),
    };
    if limit.is_some_and(|limit| limit.credits) {
        return coded("chat.notice.claudeExtraUsage", None, None);
    }
    let name = limit_name(limit.and_then(|limit| limit.window.as_deref()));
    let meanwhile = if model_window(limit) {
        "chat.notice.part.chooseModel"
    } else {
        "chat.notice.part.switchAccount"
    };
    let parts = params([("limit", name.into()), ("meanwhile", meanwhile.into())]);
    let words = params([
        ("limit", chat_notice(name, None).into()),
        ("meanwhile", chat_notice(meanwhile, None).into()),
    ]);
    let with = |mut base: Obj, more: Vec<(&str, Value)>| {
        for (name, value) in more {
            base.insert(name.to_owned(), value);
        }
        base
    };
    if let Some(at) = reset_of(limit).map(|at| at * 1000.0).filter(|at| *at > now) {
        let (resets, zoned) = reset_words(at, time_zone);
        let shown = with(words, vec![("resets", resets.clone().into())]);
        if !zoned {
            return Failure::plain(chat_notice("chat.notice.claudeLimitResets", Some(&shown)));
        }
        let keyed = with(
            parts,
            vec![
                ("resetsAt", number_value(at)),
                ("timeZone", time_zone.into()),
                ("resets", resets.into()),
            ],
        );
        return coded("chat.notice.claudeLimitResets", Some(keyed), Some(&shown));
    }
    // `said.trim().replace(/[.\s]+$/, "")`, scrubbed of secrets.
    let quoted = said
        .map(|said| trim(said).trim_end_matches(|c: char| c == '.' || is_space(c)))
        .filter(|said| !said.is_empty())
        .map(redact_secrets_in_text)
        .filter(|said| !said.is_empty());
    match quoted {
        Some(quoted) => {
            let shown = with(words, vec![("said", quoted.clone().into())]);
            let keyed = with(parts, vec![("said", quoted.into())]);
            coded("chat.notice.claudeLimitSaid", Some(keyed), Some(&shown))
        }
        None => coded("chat.notice.claudeLimit", Some(parts), Some(&words)),
    }
}

/// `claudeLimitMessage`: the English of [`claude_limit_error`].
pub fn claude_limit_message(
    limit: Option<&ClaudeLimit>,
    said: Option<&str>,
    now: f64,
    time_zone: &str,
) -> String {
    claude_limit_error(limit, said, now, time_zone).message
}

pattern!(
    version_too_old,
    r"\bClaude Code v?\d+(?:\.\d+)+ does not support this model\b",
    true
);

/// `claudeVersionTooOld`: the API refusing a model newer than the installed CLI, relayed as an
/// api-error frame ("Claude Code 2.1.268 does not support this model; version 2.1.280 or newer is
/// required…"); it names no model.
pub fn claude_version_too_old(frame: &Value, text: &str) -> bool {
    is_api_error_frame(frame) && test(version_too_old(), text)
}

/// `CLAUDE_ERROR_KINDS`: Claude Code's api-error kinds (the frame's `error`) that say the cause
/// outright.
fn error_kind(frame: &Value) -> Option<EngineFailureKind> {
    match frame.get("error").and_then(Value::as_str)? {
        "billing_error" => Some(EngineFailureKind::Credits),
        "overloaded" => Some(EngineFailureKind::Overloaded),
        "server_error" => Some(EngineFailureKind::Server),
        "rate_limit" => Some(EngineFailureKind::RateLimit),
        _ => None,
    }
}

/// `claudeApiError`: an api-error frame or error result in plain words. The frame carries `error`
/// (`billing_error`, `overloaded`, `server_error`, `rate_limit`, `invalid_request`,
/// `model_not_found`, `unknown`…) beside its text ("API Error: 529 …", "Credit balance is too
/// low"); the result repeats the text with `api_error_status`. Each is one plain row, never a
/// reply: a kind or status the server words is named, anything else keeps Claude's own words.
pub fn claude_api_error(frame: &Value, text: &str) -> Failure {
    let said = trim(text);
    let options = FailureOptions {
        kind: error_kind(frame),
        status: frame
            .get("api_error_status")
            .and_then(Value::as_f64)
            .map_or(Status::FromText, Status::Code),
        ..FailureOptions::default()
    };
    // No reset is given, so no zone is read.
    engine_failure("Claude", said, &options, "UTC").unwrap_or_else(|| Failure::plain(said))
}

/// `claudeApiErrorMessage`: the English of [`claude_api_error`].
pub fn claude_api_error_message(frame: &Value, text: &str) -> String {
    claude_api_error(frame, text).message
}

/// `claudeResultError` (`server/drivers/claude.ts`): what an error `result` says failed: its
/// `errors`, else its text in plain words, else its kind; never its synthetic message's
/// "stop_sequence", nor the subtype "success".
pub fn claude_result_error(frame: &Value) -> String {
    let errors: Vec<&str> = frame
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| {
            errors
                .iter()
                .filter_map(Value::as_str)
                .filter(|error| !trim(error).is_empty())
                .collect()
        })
        .unwrap_or_default();
    if !errors.is_empty() {
        return errors.join("; ");
    }
    if let Some(result) = frame
        .get("result")
        .and_then(Value::as_str)
        .filter(|result| !trim(result).is_empty())
    {
        return claude_api_error_message(frame, result);
    }
    // `(subtype !== "success" && subtype) || terminal_reason || "unknown"`, then `String(…)`.
    let kind = frame
        .get("subtype")
        .filter(|subtype| subtype.as_str() != Some("success") && truthy(Some(subtype)))
        .or_else(|| {
            frame
                .get("terminal_reason")
                .filter(|reason| truthy(Some(reason)))
        })
        .map_or_else(|| "unknown".to_owned(), to_string);
    format!("Claude ended the turn with an error ({kind}).")
}

pattern!(
    oauth_expired,
    r"\boauth\b(?!.{0,40}\bnot\b).{0,40}\b(?:expired|revoked)\b",
    true
);

/// `claudeOAuthExpired` (`server/drivers/claude-auth-recovery.ts`): Claude's saved sign-in ran
/// out and could not refresh, in the CLI's own words ("OAuth session expired").
pub fn claude_oauth_expired(text: &str) -> bool {
    // The pattern counts what an emoji can be: it reads the text in UTF-16 units.
    test(oauth_expired(), &units(text))
}

/// `claudeAuthFailure` (`server/drivers/claude-auth-recovery.ts`): a signed-out refusal. Only
/// CLI-marked API errors count; assistant prose about signing out does not.
pub fn claude_auth_failure(frame: &Value, text: &str) -> bool {
    is_api_error_frame(frame)
        && (frame.get("error").and_then(Value::as_str) == Some("authentication_failed")
            || classify_error(&FailureInput::Text(text), false).reason == Reason::Auth
            || claude_oauth_expired(text))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::recorded_errors::{Recorded, opt_str, real};
    use serde_json::json;

    /// A recorded `ClaudeLimit` argument: none for one not given or `null`.
    fn limit(value: &Value) -> Option<ClaudeLimit> {
        let value = real(value)?;
        value.is_object().then(|| ClaudeLimit {
            window: value
                .get("window")
                .and_then(Value::as_str)
                .map(str::to_owned),
            resets_at: value.get("resetsAt").and_then(Value::as_f64),
            credits: value.get("credits") == Some(&Value::Bool(true)),
        })
    }

    fn frame(value: &Value) -> Value {
        real(value).unwrap_or(Value::Null)
    }

    pub(crate) fn replay(data: &Recorded) {
        let now = data.now();
        let api_frame = json!({ "is_api_error_message": true });
        data.by_text("claudeOAuthExpired", |text| {
            claude_oauth_expired(text).into()
        });
        data.by_text("claudeAuthFailure", |text| {
            claude_auth_failure(&api_frame, text).into()
        });
        data.by_text("claudeVersionTooOld", |text| {
            claude_version_too_old(&json!({ "error": "unknown" }), text).into()
        });
        data.by_text("claudeUsageLimit", |text| {
            claude_usage_limit(&api_frame, text, false).into()
        });
        data.by_base_text("claudeApiError", |text| {
            let failure = claude_api_error(&json!({}), text);
            // An answer that is the text asked about, trimmed, is recorded as an echo of it.
            if failure.text.is_none()
                && failure.message == trim(text)
                && !failure.message.is_empty()
            {
                text.into()
            } else {
                failure.to_value()
            }
        });
        data.by_base_text("claudeResultError", |text| {
            let said = claude_result_error(
                &json!({ "result": text, "subtype": "error_during_execution" }),
            );
            if said == trim(text) && !said.is_empty() {
                text.into()
            } else {
                said.into()
            }
        });
        let overloaded = json!({ "error": "overloaded", "api_error_status": 529 });
        data.by_fourth_text("claudeApiErrorMessage529", |text| {
            claude_api_error_message(&overloaded, text).into()
        });
        let weekly = ClaudeLimit {
            window: Some("seven_day".to_owned()),
            ..ClaudeLimit::default()
        };
        data.by_fourth_text("claudeLimitSaid", |text| {
            claude_limit_error(Some(&weekly), Some(text), now, "UTC").to_value()
        });

        data.cases("claudeLimitRefusal", |args| {
            Some(
                claude_limit_refusal(&frame(&args[0]))
                    .map_or(Value::Null, |limit| limit.to_value()),
            )
        });
        data.cases("claudeUsageLimit", |args| {
            let refused = args[2] == Value::Bool(true);
            Some(claude_usage_limit(&frame(&args[0]), args[1].as_str().unwrap(), refused).into())
        });
        data.cases("claudeVersionTooOld", |args| {
            Some(claude_version_too_old(&frame(&args[0]), args[1].as_str().unwrap()).into())
        });
        data.cases("claudeAuthFailure", |args| {
            Some(claude_auth_failure(&frame(&args[0]), args[1].as_str().unwrap()).into())
        });
        data.cases("claudeEngineReset", |args| {
            claude_engine_reset(limit(&args[0]).as_ref())
                .map(|at| json!({ "limitResetsAt": number_value(at) }))
        });
        data.cases("claudeLimitFacts", |args| {
            Some(claude_limit_facts(limit(&args[0]).as_ref()).to_value())
        });
        data.cases("claudeLimitError", |args| {
            let failure = claude_limit_error(
                limit(&args[0]).as_ref(),
                opt_str(&args[1]),
                args[2].as_f64().unwrap(),
                args[3].as_str().unwrap(),
            );
            Some(failure.to_value())
        });
        data.cases("claudeLimitMessage", |args| {
            let said = claude_limit_message(
                limit(&args[0]).as_ref(),
                opt_str(&args[1]),
                args[2].as_f64().unwrap(),
                args[3].as_str().unwrap(),
            );
            Some(said.into())
        });
        data.cases("claudeApiError", |args| {
            Some(claude_api_error(&frame(&args[0]), args[1].as_str().unwrap()).to_value())
        });
        data.cases("claudeApiErrorMessage", |args| {
            Some(claude_api_error_message(&frame(&args[0]), args[1].as_str().unwrap()).into())
        });
        data.cases("claudeResultError", |args| {
            Some(claude_result_error(&frame(&args[0])).into())
        });
    }
}
