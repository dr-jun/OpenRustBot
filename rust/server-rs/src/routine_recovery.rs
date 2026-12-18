//! What an unattended routine run's failure turns into (`server/routine-recovery.ts`). A
//! teammate's failed thread takes the same verdict.
//!
//! # What kinds there are, and what each becomes
//!
//! [`classify_routine_failure`] reads a failure's words and its [`RoutineFailureFacts`] into one
//! [`RoutineFailureClass`]; [`recover_run`] turns that into what happens to the run:
//!
//! | Class | When | The run |
//! | --- | --- | --- |
//! | `busy` | the bot or thread is busy for now, or this server had no room to start the engine | waits and is looked at again every [`ROUTINE_BUSY_RECHECK_MS`], for at most [`ROUTINE_BUSY_WAIT_MS`]; a server with no room is waited for once |
//! | `retry` (`stalled`, `rate_limited`, `provider`, `failed`) | a stall the engine flagged, a rate limit, an overloaded or failing provider, or a failure nothing names | starts once more, after [`ROUTINE_RETRY_MS`] (60 s for a rate limit); a second failure fails it |
//! | `owner` (`signed_out`, `credits`, `usage_limit`, `setup`) | only the owner's AI account can let it through | starts again on a backup AI when one is ready; waits out a usage limit whose reset is within 12 hours and that the next scheduled run does not cover; else fails at once, and the owner is told once per bot and cause |
//! | `final` | a stall the watchdog stopped, a spent cap, a stop someone pressed, a refusal, a denied tool, a fault a second start would meet again | fails |
//!
//! A run gets one second start ([`requeue_once`]), whatever the cause.
//!
//! A run is kept as the original keeps it: an object whose properties stay in the order they were
//! first set. The clock and the host's time zone are arguments.
//!
//! Not ported: `nextScheduledRun`, which needs a routine's schedule and the next occurrence of a
//! cron expression (`server/routine-schedules.ts`); its answer is the `next_scheduled` fact here.

use serde_json::Value;

use crate::claude_limits::LimitScope;
use crate::engine_errors::{EngineFailureKind, engine_failure_kind_of};
use crate::host_fault::{HostFault, host_fault_of, out_of_processes, retry_cannot_fix};
use crate::js::{Obj, delete, get, get_str, truthy};
use crate::js_text::{number_value, pattern, reset_words, test};
use crate::notices::{ServerText, params};
use crate::retry::{FailureInput, Reason, classify_error};
use crate::routine_lines::{LineField, RoutineLine, coded_line, fitted_line};

/// How long after a failure a run's one second start comes.
pub const ROUTINE_RETRY_MS: f64 = 15_000.0;
const RATE_LIMIT_RETRY_MS: f64 = 60_000.0;
/// How often a run that waits for a busy bot is looked at again.
pub const ROUTINE_BUSY_RECHECK_MS: f64 = 30_000.0;
/// How long a run waits for a busy bot before it fails.
pub const ROUTINE_BUSY_WAIT_MS: f64 = 60.0 * 60_000.0;
/// Past this, a usage limit fails the run instead: the routine's next scheduled runs come sooner.
const LIMIT_WAIT_MS: f64 = 12.0 * 60.0 * 60_000.0;
const AFTER_RESET_MS: f64 = 60_000.0;
const WEEK_MS: f64 = 7.0 * 24.0 * 60.0 * 60_000.0;

/// `RoutineOwnerCause`: what only the owner can fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerCause {
    SignedOut,
    Credits,
    UsageLimit,
    Setup,
}

impl OwnerCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SignedOut => "signed_out",
            Self::Credits => "credits",
            Self::UsageLimit => "usage_limit",
            Self::Setup => "setup",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [
            Self::SignedOut,
            Self::Credits,
            Self::UsageLimit,
            Self::Setup,
        ]
        .into_iter()
        .find(|cause| cause.as_str() == name)
    }
}

/// `RoutineRetryCause`: why a run got its one second start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryCause {
    Stalled,
    Restarted,
    RateLimited,
    Provider,
    UsageLimit,
    Failed,
}

impl RetryCause {
    pub const ALL: [Self; 6] = [
        Self::Stalled,
        Self::Restarted,
        Self::RateLimited,
        Self::Provider,
        Self::UsageLimit,
        Self::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stalled => "stalled",
            Self::Restarted => "restarted",
            Self::RateLimited => "rate_limited",
            Self::Provider => "provider",
            Self::UsageLimit => "usage_limit",
            Self::Failed => "failed",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|cause| cause.as_str() == name)
    }

    /// `FIRST_START`: what happened to the first start, in the second start's note.
    fn first_start(self) -> &'static str {
        match self {
            Self::Stalled => "stopped when its AI stalled",
            Self::Restarted => "was cut off when OpenMausBot restarted",
            Self::RateLimited => "was stopped by a rate limit",
            Self::Provider => "failed on a temporary AI error",
            Self::UsageLimit => "was refused by the AI's usage limit",
            Self::Failed => "failed",
        }
    }
}

/// A cause the server words itself (`RoutineFailureFacts.cause`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactsCause {
    /// The turn watchdog stopped it.
    Stalled,
    /// The bot or thread is busy for now.
    Busy,
    /// A spend or turn cap (or the repeat guard) ended it.
    Cap,
    /// The server would not start it, or its start failed before the turn began.
    Refused,
}

impl FactsCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stalled => "stalled",
            Self::Busy => "busy",
            Self::Cap => "cap",
            Self::Refused => "refused",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Stalled, Self::Busy, Self::Cap, Self::Refused]
            .into_iter()
            .find(|cause| cause.as_str() == name)
    }
}

/// `RoutineFailureFacts`: what is known about a failure besides its words.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RoutineFailureFacts {
    pub cause: Option<FactsCause>,
    pub stop_reason: Option<String>,
    pub setup: Option<bool>,
    /// The engine flagged a stall (the runtime error's `stalled`).
    pub stalled: Option<bool>,
    pub trial_credit: Option<String>,
    /// Epoch milliseconds.
    pub limit_resets_at: Option<f64>,
    /// A usage limit refused it (the runtime error's `limit`).
    pub limit: Option<LimitScope>,
    /// The turn's reply came back; only a step it ran failed or wasn't allowed.
    pub partial: Option<bool>,
    pub text: Option<ServerText>,
    /// A backup engine takes over from one whose usage limit refused the run, or that is signed out.
    pub backup_ready: Option<bool>,
    /// The next run a recurring routine's schedule starts (`at`), and one interval of that schedule.
    pub next_scheduled: Option<(f64, f64)>,
}

impl RoutineFailureFacts {
    /// The facts as the original holds them, read from that object.
    pub fn from_value(value: &Value) -> Self {
        let text = |key: &str| value.get(key).and_then(Value::as_str);
        let flag = |key: &str| value.get(key).and_then(Value::as_bool);
        Self {
            cause: text("cause").and_then(FactsCause::from_name),
            stop_reason: text("stopReason").map(str::to_owned),
            setup: flag("setup"),
            stalled: flag("stalled"),
            trial_credit: text("trialCredit").map(str::to_owned),
            limit_resets_at: value.get("limitResetsAt").and_then(Value::as_f64),
            limit: text("limit").and_then(LimitScope::from_name),
            partial: flag("partial"),
            text: value.get("text").and_then(ServerText::from_value),
            backup_ready: flag("backupReady"),
            next_scheduled: value.get("nextScheduled").and_then(|next| {
                Some((next.get("at")?.as_f64()?, next.get("interval")?.as_f64()?))
            }),
        }
    }

    /// The same as an object, with only what is set.
    pub fn to_value(&self) -> Value {
        let mut out = Obj::new();
        let mut set = |key: &str, value: Option<Value>| {
            if let Some(value) = value {
                out.insert(key.to_owned(), value);
            }
        };
        set("cause", self.cause.map(|cause| cause.as_str().into()));
        set("stopReason", self.stop_reason.clone().map(Value::from));
        set("setup", self.setup.map(Value::from));
        set("stalled", self.stalled.map(Value::from));
        set("trialCredit", self.trial_credit.clone().map(Value::from));
        set("limitResetsAt", self.limit_resets_at.map(number_value));
        set("limit", self.limit.map(|limit| limit.as_str().into()));
        set("partial", self.partial.map(Value::from));
        set("text", self.text.as_ref().map(ServerText::to_value));
        set("backupReady", self.backup_ready.map(Value::from));
        set(
            "nextScheduled",
            self.next_scheduled.map(|(at, interval)| {
                Value::Object(params([
                    ("at", number_value(at)),
                    ("interval", number_value(interval)),
                ]))
            }),
        );
        Value::Object(out)
    }
}

/// `RoutineFailureClass`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RoutineFailureClass {
    /// One more start. Never for a usage limit: that is the owner's.
    Retry(RetryCause),
    Busy,
    /// `resets_at` is the usage limit's reset, in epoch milliseconds, when it is known.
    Owner {
        cause: OwnerCause,
        resets_at: Option<f64>,
    },
    Final,
}

impl RoutineFailureClass {
    /// `{ kind, cause?, resetsAt? }`.
    pub fn to_value(&self) -> Value {
        Value::Object(match *self {
            Self::Retry(cause) => {
                params([("kind", "retry".into()), ("cause", cause.as_str().into())])
            }
            Self::Busy => params([("kind", "busy".into())]),
            Self::Final => params([("kind", "final".into())]),
            Self::Owner { cause, resets_at } => {
                let mut out = params([("kind", "owner".into()), ("cause", cause.as_str().into())]);
                if let Some(at) = resets_at {
                    out.insert("resetsAt".to_owned(), number_value(at));
                }
                out
            }
        })
    }
}

// Matched from the start of the failure, so a provider's error text ("HTTP 429: Rate limit
// reached") never reads as a spent budget.
pattern!(
    cap_stop,
    r"^(?:stopped after \d+ [a-z ]+ without a final answer|model-call limit reached)",
    true
);

/// `classifyContinuable(…) === "cap"` (`server/turn-continuation.ts`): the failure is a spent
/// budget.
pub fn is_spent_cap(failure: &str) -> bool {
    test(cap_stop(), failure)
}

/// `classifyRoutineFailure`: any failure gets one automatic retry, except a stall the turn
/// watchdog stopped (its Chief hears instead), a stop someone pressed or typed, a refusal, a spent
/// cap, and a fault a second start would meet again (no process could start, a full disk, a tool
/// server that is down). Routine runs and teammate threads both judge by this.
pub fn classify_routine_failure(failure: &str, facts: &RoutineFailureFacts) -> RoutineFailureClass {
    use RoutineFailureClass as Class;
    let stop_reason = facts.stop_reason.as_deref();
    // The server had no room to start the run's engine: the run waits and starts again, as for a busy bot.
    if facts.cause == Some(FactsCause::Busy) || out_of_processes(failure) {
        return Class::Busy;
    }
    if matches!(facts.cause, Some(FactsCause::Stalled | FactsCause::Cap)) {
        return Class::Final;
    }
    // A turn someone ended on purpose, the AI declined, or a tool call the person denied or that
    // failed after its corrective rounds: a second start would undo or repeat it.
    if matches!(
        stop_reason,
        Some("cancelled" | "interrupted" | "refusal" | "tool_error")
    ) {
        return Class::Final;
    }
    if is_spent_cap(failure) {
        return Class::Final;
    }
    let fault = host_fault_of(failure, stop_reason);
    if fault.is_some_and(|fault| fault != HostFault::SignedOut && retry_cannot_fix(fault)) {
        return Class::Final;
    }
    if facts.stalled == Some(true) {
        return Class::Retry(RetryCause::Stalled);
    }
    let engine = engine_failure_kind_of(failure);
    let verdict = classify_error(&FailureInput::Text(failure), false);
    let trial = facts
        .trial_credit
        .as_deref()
        .is_some_and(|credit| !credit.is_empty());
    let resets_at = facts
        .limit_resets_at
        .filter(|at| *at != 0.0 && !at.is_nan());
    if trial || (engine == Some(EngineFailureKind::Credits) && facts.limit.is_none()) {
        return Class::Owner {
            cause: OwnerCause::Credits,
            resets_at: None,
        };
    }
    if facts.limit.is_some()
        || resets_at.is_some()
        || stop_reason == Some("quota")
        || engine == Some(EngineFailureKind::UsageLimit)
    {
        return Class::Owner {
            cause: OwnerCause::UsageLimit,
            resets_at,
        };
    }
    let owner = |cause| Class::Owner {
        cause,
        resets_at: None,
    };
    if stop_reason == Some("auth_required") || verdict.reason == Reason::Auth {
        return owner(OwnerCause::SignedOut);
    }
    if verdict.reason == Reason::Quota {
        return owner(OwnerCause::Credits);
    }
    if facts.setup == Some(true)
        || matches!(stop_reason, Some("update_required" | "setup_required"))
    {
        return owner(OwnerCause::Setup);
    }
    if engine == Some(EngineFailureKind::RateLimit) || verdict.reason == Reason::RateLimited {
        return Class::Retry(RetryCause::RateLimited);
    }
    if matches!(
        engine,
        Some(EngineFailureKind::Overloaded | EngineFailureKind::Server)
    ) || verdict.transient
    {
        return Class::Retry(RetryCause::Provider);
    }
    // A failure nothing above names (a crash, an exit before the result): one more start. A
    // refused start or a named refusal never.
    let refused = matches!(
        engine,
        Some(
            EngineFailureKind::Refused
                | EngineFailureKind::ToolSchema
                | EngineFailureKind::ToolCount
        )
    );
    if verdict.reason == Reason::Unknown && facts.cause != Some(FactsCause::Refused) && !refused {
        Class::Retry(RetryCause::Failed)
    } else {
        Class::Final
    }
}

/// `dispatchRefusal`: why the turn's start would not start a run, from the `code` its error
/// carries when that is a string and the `status` when that is a number: busy for now, the
/// workspace spend cap, or any other refusal. A start that threw without a status or code (an
/// engine that would not spawn) is a failure like any other.
pub fn dispatch_refusal(code: Option<&str>, status: Option<f64>) -> RoutineFailureFacts {
    let cause = match code {
        Some("thread_busy" | "thread_limit" | "workspace_busy" | "settling") => {
            Some(FactsCause::Busy)
        }
        Some("spend_cap") => Some(FactsCause::Cap),
        Some(_) => Some(FactsCause::Refused),
        None => status
            .is_some_and(|status| (400.0..500.0).contains(&status))
            .then_some(FactsCause::Refused),
    };
    RoutineFailureFacts {
        cause,
        ..RoutineFailureFacts::default()
    }
}

/// `retriesTeammateThread`: whether a failed teammate thread is run once more by itself before
/// its Chief hears of it.
pub fn retries_teammate_thread(failure: &str, facts: &RoutineFailureFacts) -> bool {
    matches!(
        classify_routine_failure(failure, facts),
        RoutineFailureClass::Retry(_)
    )
}

/// `engineFacts`: the facts a `runtime.error` event carries: `setup`, `stalled`, `trialCredit`,
/// `limitResetsAt`, `limit`, `partial`, `text`.
pub fn engine_facts(event: &Value) -> RoutineFailureFacts {
    let facts = RoutineFailureFacts::from_value(event);
    RoutineFailureFacts {
        cause: None,
        stop_reason: None,
        backup_ready: None,
        next_scheduled: None,
        ..facts
    }
}

/// `whenParams`: a moment in the host's time zone with its name, as a line's values:
/// `{ resets, resetsAt, timeZone }`, or `{ resets }` in UTC when the host's zone is not one.
pub fn when_params(at: f64, host_zone: &str) -> Obj {
    let (resets, zoned) = reset_words(at, host_zone);
    let mut out = params([("resets", resets.into())]);
    if zoned {
        out.insert("resetsAt".to_owned(), number_value(at));
        out.insert("timeZone".to_owned(), host_zone.into());
    }
    out
}

/// `Object.assign(run, line.codes, { attention: line.text })`.
fn attend(run: &mut Obj, line: &RoutineLine) {
    line.assign_codes(run);
    run.insert("attention".to_owned(), line.text.clone().into());
}

/// `requeueOnce`: queues the run's one second start, at `at` or else [`ROUTINE_RETRY_MS`] (60 s
/// for a rate limit) after `now`; false when it already had it or is not a bot's run.
pub fn requeue_once(
    run: &mut Obj,
    cause: RetryCause,
    failure: &str,
    now: f64,
    at: Option<f64>,
    host_zone: &str,
) -> bool {
    if get_str(run, "target") != Some("bot") || get(run, "retried").is_some() {
        return false;
    }
    let at = at.unwrap_or(
        now + if cause == RetryCause::RateLimited {
            RATE_LIMIT_RETRY_MS
        } else {
            ROUTINE_RETRY_MS
        },
    );
    run.insert("status".to_owned(), "queued".into());
    run.insert("retried".to_owned(), cause.as_str().into());
    run.insert("retryAt".to_owned(), number_value(at));
    let line = match cause {
        RetryCause::UsageLimit => coded_line(
            LineField::Attention,
            "routines.server.limitWait",
            Some(&when_params(at, host_zone)),
        ),
        RetryCause::Restarted => coded_line(
            LineField::Attention,
            "routines.server.retryAfterRestart",
            None,
        ),
        RetryCause::Stalled
        | RetryCause::RateLimited
        | RetryCause::Provider
        | RetryCause::Failed => {
            // RETRY_WHY
            let why = match cause {
                RetryCause::Stalled => "routines.server.part.stalled",
                RetryCause::RateLimited => "routines.server.part.rateLimited",
                RetryCause::Provider => "routines.server.part.provider",
                _ => "routines.server.part.failed",
            };
            coded_line(
                LineField::Attention,
                "routines.server.retryAfter",
                Some(&params([("why", why.into()), ("failure", failure.into())])),
            )
        }
    };
    attend(run, &line);
    delete(run, "error");
    true
}

/// `retryNote`: the second start's own line, so a run that already did part of its work does not
/// do it twice.
pub fn retry_note(cause: RetryCause) -> String {
    format!(
        "[OpenMausBot: this run's first start {} before it finished. If it already did part of the work, check what it did (files, messages sent, anything started) so nothing is done twice; then finish the routine.]",
        cause.first_start()
    )
}

/// `continueNote`: the second start's whole message when the first start's is already in the
/// conversation: the routine's instructions, attachments and previous-run excerpt are read from
/// there and not sent, and paid for, a second time.
pub fn continue_note(cause: RetryCause) -> String {
    format!(
        "[OpenMausBot: this run's first start {} before it finished. The routine's instructions are in the message above and are not repeated here. Check what the first start already did (files, messages sent, anything started) so nothing is done twice; then finish the routine.]",
        cause.first_start()
    )
}

/// One message of the conversation a second start continues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionMessage<'a> {
    pub role: &'a str,
    pub text: Option<&'a str>,
}

/// `sessionHolds`: whether the conversation a second start continues still holds the first
/// start's message (`prompt`) for its engine: a session it resumes does, and a replayed one only
/// while that message and all after it fit the replay's budget (`max_messages`: 40 when none).
pub fn session_holds(
    resumes: bool,
    messages: &[SessionMessage<'_>],
    prompt: &str,
    budget_bytes: usize,
    max_messages: Option<usize>,
) -> bool {
    let Some(at) = messages
        .iter()
        .rposition(|message| message.role == "user" && message.text == Some(prompt))
    else {
        return false;
    };
    if resumes {
        return true;
    }
    let replayed = &messages[at..];
    replayed.len() <= max_messages.unwrap_or(40)
        && replayed
            .iter()
            .map(|message| message.text.map_or(0, str::len))
            .sum::<usize>()
            <= budget_bytes
}

// A routine that calls a /command, which is only expanded where it is sent.
pattern!(slash_command, r"(?:^|\s)\/[A-Za-z][\w:-]*", false);

/// `startPrompt`: what a run's start sends: `first`, what its first start sent, alone; for the one
/// second start (`retried`), the short note when the engine resumes a session that already holds
/// `first` (`said`), else `first` again with the note. A second start moved to a backup AI
/// (`attention_code`), waiting out a usage limit, or of a routine that calls a /command starts
/// afresh, and `said` is not asked.
pub fn start_prompt(
    retried: Option<RetryCause>,
    attention_code: Option<&str>,
    prompt: &str,
    first: &str,
    said: impl FnOnce(&str) -> bool,
) -> String {
    let Some(retried) = retried else {
        return first.to_owned();
    };
    let afresh = retried == RetryCause::UsageLimit
        || matches!(
            attention_code,
            Some("routines.server.backupSignedOut" | "routines.server.backupAi")
        )
        || test(slash_command(), prompt);
    if !afresh && said(first) {
        continue_note(retried)
    } else {
        format!("{first}\n\n{}", retry_note(retried))
    }
}

/// `RoutineOwnerNotice`: the owner was told of this cause for this bot, at this moment.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnerNotice {
    pub bot_id: String,
    pub cause: OwnerCause,
    pub at: f64,
}

impl OwnerNotice {
    /// `{ botId, cause, at }`.
    pub fn to_value(&self) -> Value {
        Value::Object(params([
            ("botId", self.bot_id.clone().into()),
            ("cause", self.cause.as_str().into()),
            ("at", number_value(self.at)),
        ]))
    }
}

/// What the owner is told about a recovery (`RoutineRecovery.alert`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Alert {
    /// No `alert` property: the caller words the notification itself.
    Unset,
    /// `null`: stay quiet, the owner was already told.
    Quiet,
    /// `{ detail }`: the notification's own words.
    Say(String),
}

/// `RoutineRecovery`: what a failed attempt became.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutineRecovery {
    /// The run was changed in place and waits for its next start.
    Queued { alert: Option<String> },
    /// The run is the caller's to fail with `error`.
    Failed { error: String, alert: Alert },
}

impl RoutineRecovery {
    /// `{ queued: true, alert? }` or `{ queued: false, error, alert? }`.
    pub fn to_value(&self) -> Value {
        let detail = |detail: &String| Value::Object(params([("detail", detail.clone().into())]));
        Value::Object(match self {
            Self::Queued { alert } => {
                let mut out = params([("queued", true.into())]);
                if let Some(alert) = alert {
                    out.insert("alert".to_owned(), detail(alert));
                }
                out
            }
            Self::Failed { error, alert } => {
                let mut out = params([("queued", false.into()), ("error", error.clone().into())]);
                match alert {
                    Alert::Unset => {}
                    Alert::Quiet => {
                        out.insert("alert".to_owned(), Value::Null);
                    }
                    Alert::Say(alert) => {
                        out.insert("alert".to_owned(), detail(alert));
                    }
                }
                out
            }
        })
    }
}

const TRIAL_ACTION: &str = "The trial Claude credit can't run this. Sign in with your own Claude or ChatGPT account, or add an API key.";

/// `recoverRun`: what a failed attempt becomes. A queued run is changed in place; a failing one is
/// the caller's to fail with the answer's `error`. `notices` is what the owner was already told,
/// and grows when this tells them something new.
pub fn recover_run(
    run: &mut Obj,
    failure: &str,
    facts: &RoutineFailureFacts,
    now: f64,
    notices: &mut Vec<OwnerNotice>,
    host_zone: &str,
) -> RoutineRecovery {
    use RoutineFailureClass as Class;
    let verdict = if get_str(run, "target") == Some("bot") {
        classify_routine_failure(failure, facts)
    } else {
        Class::Final
    };
    let failure_params = || params([("failure", failure.into())]);
    let again = if truthy(get(run, "retried")) {
        coded_line(
            LineField::Error,
            "routines.server.failedAfterRetry",
            Some(&failure_params()),
        )
    } else {
        fitted_line(LineField::Error, failure, facts.text.as_ref())
    };
    let failed = |run: &mut Obj, line: &RoutineLine, alert: Alert| {
        line.assign_codes(run);
        RoutineRecovery::Failed {
            error: line.text.clone(),
            alert,
        }
    };
    let backup_ready = facts.backup_ready == Some(true);
    let (cause, reset) = match verdict {
        Class::Busy => {
            // A server with no room to start the run's engine is waited for once, behind the
            // server's own wait for room; a second refusal fails the run with it.
            let no_room = out_of_processes(failure);
            if no_room && truthy(get(run, "roomWaited")) {
                return failed(run, &again, Alert::Unset);
            }
            if no_room {
                run.insert("roomWaited".to_owned(), true.into());
            }
            // `run.deferredAt ??= now`
            if get(run, "deferredAt").is_none_or(Value::is_null) {
                run.insert("deferredAt".to_owned(), number_value(now));
            }
            let deferred_at = get(run, "deferredAt")
                .and_then(Value::as_f64)
                .unwrap_or(f64::NAN);
            // A run of checked items waits as long as its bot is busy with the person, which is
            // not a failure; a server with no room to start it is held to the same hour as any.
            if now - deferred_at >= ROUTINE_BUSY_WAIT_MS
                && (get(run, "checkKey").is_none() || no_room)
            {
                let line = coded_line(
                    LineField::Error,
                    "routines.server.stillBusy",
                    Some(&params([
                        ("minutes", number_value(ROUTINE_BUSY_WAIT_MS / 60_000.0)),
                        ("failure", failure.into()),
                    ])),
                );
                return failed(run, &line, Alert::Unset);
            }
            run.insert("status".to_owned(), "queued".into());
            run.insert(
                "retryAt".to_owned(),
                number_value(now + ROUTINE_BUSY_RECHECK_MS),
            );
            let line = coded_line(
                LineField::Attention,
                "routines.server.waitingToStart",
                Some(&failure_params()),
            );
            attend(run, &line);
            delete(run, "error");
            return RoutineRecovery::Queued { alert: None };
        }
        Class::Retry(cause) => {
            return if requeue_once(run, cause, failure, now, None, host_zone) {
                RoutineRecovery::Queued { alert: None }
            } else {
                failed(run, &again, Alert::Unset)
            };
        }
        Class::Final => return failed(run, &again, Alert::Unset),
        Class::Owner { cause, resets_at } => (cause, resets_at),
    };
    let soon = Some(now + ROUTINE_RETRY_MS);
    if cause == OwnerCause::UsageLimit
        && backup_ready
        && requeue_once(run, RetryCause::UsageLimit, failure, now, soon, host_zone)
    {
        attend(
            run,
            &coded_line(LineField::Attention, "routines.server.backupAi", None),
        );
        return RoutineRecovery::Queued { alert: None };
    }
    // A signed-out AI's run starts again on the backup the person chose; its start there says
    // once that it needs signing in.
    if cause == OwnerCause::SignedOut
        && backup_ready
        && requeue_once(run, RetryCause::Failed, failure, now, soon, host_zone)
    {
        attend(
            run,
            &coded_line(
                LineField::Attention,
                "routines.server.backupSignedOut",
                None,
            ),
        );
        return RoutineRecovery::Queued { alert: None };
    }
    // `firstNotice`
    let bot_id = get_str(run, "botId").unwrap_or_default().to_owned();
    let first = !notices
        .iter()
        .any(|notice| notice.bot_id == bot_id && notice.cause == cause);
    if first {
        notices.push(OwnerNotice {
            bot_id,
            cause,
            at: now,
        });
    }
    // A recurring routine's next scheduled run, due within one interval after the reset, does
    // the same work: no start at the reset.
    let next_covers = reset
        .zip(facts.next_scheduled)
        .is_some_and(|(reset, (at, interval))| at <= reset + interval);
    if let Some(reset) =
        reset.filter(|reset| !next_covers && *reset > now && reset - now <= LIMIT_WAIT_MS)
    {
        let again_at = reset + AFTER_RESET_MS;
        if requeue_once(
            run,
            RetryCause::UsageLimit,
            failure,
            now,
            Some(again_at),
            host_zone,
        ) {
            let alert = first.then(|| {
                format!(
                    "This bot's AI reached its usage limit. This run starts again at {}.",
                    reset_words(again_at, host_zone).0
                )
            });
            return RoutineRecovery::Queued { alert };
        }
    }
    run.insert("ownerCause".to_owned(), cause.as_str().into());
    let trial = facts
        .trial_credit
        .as_deref()
        .is_some_and(|credit| !credit.is_empty());
    // OWNER_ACTION, and for a setup the failure's own words.
    let action = match cause {
        OwnerCause::Setup => failure,
        OwnerCause::Credits if trial => TRIAL_ACTION,
        OwnerCause::SignedOut => "This bot's AI is signed out. Sign in again in Settings → AI.",
        OwnerCause::Credits => {
            "This bot's AI account is out of credit. Add credit with the provider, or choose another AI for this bot."
        }
        OwnerCause::UsageLimit => {
            "This bot's AI reached its usage limit. Its routines work again once it resets, or choose another AI for this bot now."
        }
    };
    let line = match cause {
        OwnerCause::SignedOut => coded_line(
            LineField::Error,
            "routines.server.signedOut",
            Some(&failure_params()),
        ),
        OwnerCause::Setup => fitted_line(LineField::Error, failure, None),
        _ => fitted_line(LineField::Error, failure, facts.text.as_ref()),
    };
    let alert = if first {
        Alert::Say(action.to_owned())
    } else {
        Alert::Quiet
    };
    failed(run, &line, alert)
}

/// `loadOwnerNotices`: the notices a saved value holds, the last 500 of them; what is not a notice
/// is left out.
pub fn load_owner_notices(value: &Value) -> Vec<OwnerNotice> {
    let notices: Vec<OwnerNotice> = value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|notice| {
                    Some(OwnerNotice {
                        bot_id: notice.get("botId")?.as_str()?.to_owned(),
                        cause: OwnerCause::from_name(notice.get("cause")?.as_str()?)?,
                        at: notice.get("at")?.as_f64()?,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let skip = notices.len().saturating_sub(500);
    notices.into_iter().skip(skip).collect()
}

/// `weekRuns`: how many of a routine's runs of the last seven days ended, and how many of those
/// well; none when there were none. A missed row that only counts skipped occurrences the owner
/// was not told about is not a run.
pub fn week_runs(runs: &[Obj], routine_id: &str, now: f64) -> Option<(u32, u32)> {
    let (mut ok, mut total) = (0, 0);
    for run in runs {
        let status = get_str(run, "status").unwrap_or_default();
        // `isCountedSkip`
        let counted_skip = get(run, "skipped")
            .is_some_and(|skipped| skipped.get("told") != Some(&Value::Bool(true)));
        let ended_at = get(run, "finishedAt")
            .filter(|at| !at.is_null())
            .or_else(|| get(run, "createdAt"))
            .and_then(Value::as_f64)
            .unwrap_or(f64::NAN);
        if get_str(run, "routineId") != Some(routine_id)
            || !matches!(status, "completed" | "failed" | "missed")
            || counted_skip
            || ended_at < now - WEEK_MS
        {
            continue;
        }
        total += 1;
        if status == "completed" {
            ok += 1;
        }
    }
    (total > 0).then_some((ok, total))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::js::clean;
    use crate::js_text::number_string;
    use crate::recorded_errors::{Recorded, opt_f64, opt_str, real, real_obj};
    use serde_json::json;

    fn facts(value: &Value) -> RoutineFailureFacts {
        real(value).map_or_else(RoutineFailureFacts::default, |facts| {
            RoutineFailureFacts::from_value(&facts)
        })
    }

    /// The class on one line, as `scripts/record-errors.mjs` writes it.
    fn class_line(class: RoutineFailureClass) -> Value {
        match class {
            RoutineFailureClass::Retry(cause) => format!("retry:{}", cause.as_str()),
            RoutineFailureClass::Busy => "busy".to_owned(),
            RoutineFailureClass::Final => "final".to_owned(),
            RoutineFailureClass::Owner { cause, resets_at } => format!(
                "owner:{}{}",
                cause.as_str(),
                resets_at.map_or_else(String::new, |at| format!("@{}", number_string(at)))
            ),
        }
        .into()
    }

    fn cause(value: &Value) -> RetryCause {
        RetryCause::from_name(value.as_str().unwrap()).unwrap()
    }

    pub(crate) fn replay(data: &Recorded) {
        let zone = data.host_zone();
        let c = data.constants();
        assert_eq!(ROUTINE_RETRY_MS, c["ROUTINE_RETRY_MS"].as_f64().unwrap());
        assert_eq!(
            ROUTINE_BUSY_RECHECK_MS,
            c["ROUTINE_BUSY_RECHECK_MS"].as_f64().unwrap()
        );
        assert_eq!(
            ROUTINE_BUSY_WAIT_MS,
            c["ROUTINE_BUSY_WAIT_MS"].as_f64().unwrap()
        );
        let none = RoutineFailureFacts::default();

        data.by_text("classifyContinuable", |text| {
            if is_spent_cap(text) {
                "cap".into()
            } else {
                Value::Null
            }
        });
        data.by_text("classifyRoutineFailure", |text| {
            class_line(classify_routine_failure(text, &none))
        });
        data.by_text("retriesTeammateThread", |text| {
            retries_teammate_thread(text, &none).into()
        });
        data.matrix("classifyRoutineFailure", |text, given| {
            class_line(classify_routine_failure(text, &facts(given)))
        });
        data.matrix("retriesTeammateThread", |text, given| {
            retries_teammate_thread(text, &facts(given)).into()
        });
        // The class as the object it is, beside the one-line form above.
        assert_eq!(
            classify_routine_failure(
                "x",
                &facts(&json!({ "limitResetsAt": 5, "limit": "model" }))
            )
            .to_value(),
            json!({ "kind": "owner", "cause": "usage_limit", "resetsAt": 5 })
        );

        data.cases("dispatchRefusal", |args| {
            let error = real(&args[0]).unwrap_or(Value::Null);
            let code = error.get("code").and_then(Value::as_str);
            let status = error.get("status").and_then(Value::as_f64);
            Some(dispatch_refusal(code, status).to_value())
        });
        data.cases("engineFacts", |args| {
            Some(engine_facts(&args[0]).to_value())
        });
        data.cases("whenParams", |args| {
            Some(Value::Object(when_params(args[0].as_f64().unwrap(), zone)))
        });
        data.cases("retryNote", |args| Some(retry_note(cause(&args[0])).into()));
        data.cases("continueNote", |args| {
            Some(continue_note(cause(&args[0])).into())
        });
        data.cases("sessionHolds", |args| {
            let input = real(&args[0]).unwrap();
            let messages: Vec<SessionMessage<'_>> = input["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|message| SessionMessage {
                    role: message["role"].as_str().unwrap(),
                    text: message.get("text").and_then(Value::as_str),
                })
                .collect();
            Some(
                session_holds(
                    input["resumes"].as_bool().unwrap(),
                    &messages,
                    input["prompt"].as_str().unwrap(),
                    input["budgetBytes"].as_u64().unwrap() as usize,
                    input
                        .get("maxMessages")
                        .and_then(Value::as_u64)
                        .map(|max| max as usize),
                )
                .into(),
            )
        });
        data.cases("startPrompt", |args| {
            let run = &args[0];
            let said = args[3].as_bool().unwrap();
            Some(
                start_prompt(
                    run.get("retried")
                        .and_then(Value::as_str)
                        .and_then(RetryCause::from_name),
                    run.get("attentionCode").and_then(Value::as_str),
                    args[1].as_str().unwrap(),
                    args[2].as_str().unwrap(),
                    |_| said,
                )
                .into(),
            )
        });
        data.cases("loadOwnerNotices", |args| {
            let value = real(&args[0]).unwrap_or(Value::Null);
            Some(
                load_owner_notices(&value)
                    .iter()
                    .map(OwnerNotice::to_value)
                    .collect(),
            )
        });
        data.cases("weekRuns", |args| {
            let runs: Vec<Obj> = args[0]
                .as_array()
                .unwrap()
                .iter()
                .map(|run| run.as_object().unwrap().clone())
                .collect();
            week_runs(&runs, args[1].as_str().unwrap(), args[2].as_f64().unwrap())
                .map(|(ok, total)| json!({ "ok": ok, "total": total }))
        });

        // A run changes in place: what a call leaves of it is compared beside its answer.
        data.cases_whole("requeueOnce", |args| {
            let mut run = real_obj(&args[0]).unwrap();
            let queued = requeue_once(
                &mut run,
                cause(&args[1]),
                args[2].as_str().unwrap(),
                args[3].as_f64().unwrap(),
                opt_f64(&args[4]),
                zone,
            );
            json!({ "out": queued, "run": clean(&Value::Object(run)) })
        });
        let runs = data.fixtures("runs");
        let failures = data.fixtures("failures");
        let all_facts = data.fixtures("facts");
        let notice_sets = data.fixtures("notices");
        data.cases_whole("recoverRun", |args| {
            let at = |index: usize| args[index].as_u64().unwrap() as usize;
            let mut run = runs[at(0)].as_object().unwrap().clone();
            let before = load_owner_notices(&notice_sets[at(3)]);
            let mut notices = before.clone();
            let recovery = recover_run(
                &mut run,
                opt_str(&failures[at(1)]).unwrap(),
                &facts(&all_facts[at(2)]),
                data.now(),
                &mut notices,
                zone,
            );
            assert_eq!(
                notices[..before.len()],
                before[..],
                "an earlier notice changed"
            );
            let told: Vec<Value> = notices[before.len()..]
                .iter()
                .map(OwnerNotice::to_value)
                .collect();
            json!({ "out": recovery.to_value(), "run": clean(&Value::Object(run)), "told": told })
        });
    }
}
