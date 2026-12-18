//! A routine run's fixed lines (`server/routine-lines.ts`): what a run's `error` and `attention`
//! say, and the key and values a client words them by.
//!
//! Ported: `ROUTINE_LINE`, `RUN_LINE_MAX`, `routineLine`, `fittedLine`, `codedLine`,
//! `runLineFields`. Not ported: `applyCheckResult`, `clipRunOutput` and `keptRunOutput`, which
//! belong to a routine's checks and its stored reply.

use std::sync::OnceLock;

use serde_json::Value;

use crate::js::{Obj, slice_utf16, undefined, utf16_len};
use crate::js_text::{Pattern, regex};
use crate::notices::{
    ServerText, chat_notice_template, format_server_text, is_reference_param, redact_params,
};
use crate::redact::redact_secrets_in_text;

/// `RUN_LINE_MAX`: how many UTF-16 units of a line a run keeps.
pub const RUN_LINE_MAX: usize = 500;

/// Which of a run's two lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineField {
    Error,
    Attention,
}

impl LineField {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Attention => "attention",
        }
    }
}

/// `RoutineLine`: a line's stored English, and its key and values while those rebuild that
/// English byte for byte (`codes`: `errorCode`/`errorParams` or `attentionCode`/`attentionParams`).
#[derive(Debug, Clone, PartialEq)]
pub struct RoutineLine {
    pub field: LineField,
    pub text: String,
    pub code: Option<String>,
    pub params: Option<Obj>,
}

impl RoutineLine {
    /// `Object.assign(run, line.codes)`: both of the field's code properties are set, to
    /// `undefined` when the line has none, so an older line's code never outlives its words.
    pub fn assign_codes(&self, run: &mut Obj) {
        let field = self.field.as_str();
        run.insert(
            format!("{field}Code"),
            self.code.clone().map_or_else(undefined, Value::String),
        );
        run.insert(
            format!("{field}Params"),
            self.params.clone().map_or_else(undefined, Value::Object),
        );
    }

    /// `runLineFields`: the codes and the line itself, as a run's properties.
    pub fn fields(&self) -> Obj {
        let mut out = Obj::new();
        self.assign_codes(&mut out);
        out.insert(
            self.field.as_str().to_owned(),
            Value::String(self.text.clone()),
        );
        out
    }
}

/// A line's English by its key: a routine line, else a chat notice.
fn template(key: &str) -> Option<&'static str> {
    ROUTINE_LINE
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, english)| *english)
        .or_else(|| chat_notice_template(key))
}

fn composed(key: &str, params: Option<&Obj>) -> Option<String> {
    let line = template(key)?;
    let words: Option<Obj> = params.map(|params| {
        params
            .iter()
            .map(|(name, value)| {
                let piece = is_reference_param(name, value)
                    .then(|| value.as_str().and_then(template))
                    .flatten();
                let value = piece.map_or_else(
                    || value.clone(),
                    |english| Value::String(english.to_owned()),
                );
                (name.clone(), value)
            })
            .collect()
    });
    Some(format_server_text(line, words.as_ref()))
}

/// `routineLine`: a line of the catalog in English.
///
/// # Panics
///
/// On a key neither catalog holds, where the original (past its type checker) answers
/// `undefined`.
pub fn routine_line(key: &str, params: Option<&Obj>) -> String {
    composed(key, params).unwrap_or_else(|| panic!("no routine line {key}"))
}

/// `fittedLine`: `english` scrubbed of secrets and cut to [`RUN_LINE_MAX`], with `text`'s key and
/// values only when they rebuild what is stored. A line cut short keeps its code when its last
/// placeholder is the template's end and holds plain words: that value is cut by as much.
pub fn fitted_line(field: LineField, english: &str, text: Option<&ServerText>) -> RoutineLine {
    static LAST: OnceLock<Pattern> = OnceLock::new();
    let full = redact_secrets_in_text(english);
    let stored = slice_utf16(&full, 0, RUN_LINE_MAX);
    let none = |stored: String| RoutineLine {
        field,
        text: stored,
        code: None,
        params: None,
    };
    let Some((text, line)) = text.and_then(|text| Some((text, template(&text.key)?))) else {
        return none(stored);
    };
    let mut params = text.params.as_ref().map(redact_params);
    let last = LAST
        .get_or_init(|| regex(r"\{(\w+)\}$", false))
        .find(line)
        .and_then(|found| found.get(1));
    let (full_len, stored_len) = (utf16_len(&full), utf16_len(&stored));
    if let (true, Some(last), Some(params)) = (stored_len != full_len, last, params.as_mut()) {
        let cut = params
            .get(last)
            .filter(|value| !is_reference_param(last, value))
            .and_then(Value::as_str)
            .map(|value| {
                let keep = utf16_len(value).saturating_sub(full_len - stored_len);
                slice_utf16(value, 0, keep)
            });
        if let Some(cut) = cut {
            params.insert(last.to_owned(), Value::String(cut));
        }
    }
    if composed(&text.key, params.as_ref()).as_deref() != Some(stored.as_str()) {
        return none(stored);
    }
    RoutineLine {
        field,
        text: stored,
        code: Some(text.key.clone()),
        params,
    }
}

/// `codedLine`: a line of the catalog, fitted.
///
/// # Panics
///
/// As [`routine_line`].
pub fn coded_line(field: LineField, key: &str, params: Option<&Obj>) -> RoutineLine {
    let safe = params.map(redact_params);
    let english = routine_line(key, safe.as_ref());
    fitted_line(
        field,
        &english,
        Some(&ServerText {
            key: key.to_owned(),
            params: safe,
        }),
    )
}

/// `ROUTINE_LINE`: each line's English, by its key.
pub const ROUTINE_LINE: [(&str, &str); 48] = [
    (
        "routines.server.checksFailed",
        "The checks could not run; they try again at the next check.",
    ),
    (
        "routines.server.nothingNew",
        "Nothing new since the last check",
    ),
    (
        "routines.server.limitWait",
        "Waiting for the AI's usage limit to reset; this run starts again at {resets}",
    ),
    (
        "routines.server.retryAfter",
        "Starting again shortly after {why}: {failure}",
    ),
    (
        "routines.server.retryAfterRestart",
        "Starting again shortly after OpenMausBot restarted while it ran",
    ),
    (
        "routines.server.backupAi",
        "Starting again on the backup AI: this bot's AI reached its usage limit",
    ),
    (
        "routines.server.waitingToStart",
        "Waiting to start: {failure}",
    ),
    (
        "routines.server.stillBusy",
        "Did not start: still busy after {minutes} minutes ({failure})",
    ),
    (
        "routines.server.failedAfterRetry",
        "Failed after one automatic retry: {failure}",
    ),
    (
        "routines.server.signedOut",
        "This bot's AI is signed out. Sign in again in Settings → AI. The AI said: “{failure}”",
    ),
    ("routines.server.part.stalled", "the AI stalled"),
    ("routines.server.part.rateLimited", "a rate limit"),
    ("routines.server.part.provider", "a temporary error"),
    ("routines.server.part.failed", "a failure"),
    (
        "routines.server.backupSignedOut",
        "Starting again on the backup AI: this bot's AI is signed out",
    ),
    (
        "routines.server.busyTooLong",
        "Did not run: the bot was busy for more than {minutes} minutes",
    ),
    (
        "routines.server.overLimit",
        "Stopped: this run ran longer than the {hours}-hour limit",
    ),
    (
        "routines.server.overOwnLimit",
        "Stopped after reaching the {minutes}-minute run limit",
    ),
    (
        "routines.server.stopPending",
        "Its turn has not confirmed that it stopped. The next run waits for that, up to {minutes} minutes.",
    ),
    (
        "routines.server.stopUnconfirmed",
        "Its turn never confirmed that it stopped, so the next run started without that.",
    ),
    ("routines.server.skippedOne", "Skipped because {why}"),
    (
        "routines.server.skippedMany",
        "Skipped {count} scheduled runs because {why}",
    ),
    (
        "routines.server.startSkippedOne",
        "Not run at this start because {why}",
    ),
    (
        "routines.server.startSkippedMany",
        "Not run at {count} starts because {why}",
    ),
    (
        "routines.server.part.stillWaiting",
        "the previous run of this routine is still waiting",
    ),
    (
        "routines.server.part.stillRunning",
        "the previous run of this routine is still running",
    ),
    (
        "routines.server.part.notStarted",
        "the previous run of this routine has not started yet",
    ),
    (
        "routines.server.part.computerNoStart",
        "its cloud desktop has not started, so its next tries are spaced out",
    ),
    (
        "routines.server.part.runsFailed",
        "its last runs failed, so its next tries are spaced out",
    ),
    (
        "routines.server.part.restartedSoon",
        "OpenMausBot started again soon after the start that last ran it",
    ),
    (
        "routines.server.capSkippedOne",
        "Skipped: {why} ({amount}) is reached. Runs start again after {resets}",
    ),
    (
        "routines.server.capSkippedMany",
        "Skipped {count} runs: {why} ({amount}) is reached. Runs start again after {resets}",
    ),
    (
        "routines.server.part.capServerDay",
        "the daily usage cap for all bots",
    ),
    (
        "routines.server.part.capServerMonth",
        "the monthly usage cap for all bots",
    ),
    (
        "routines.server.part.capBotDay",
        "this bot’s daily usage cap",
    ),
    (
        "routines.server.part.capBotMonth",
        "this bot’s monthly usage cap",
    ),
    ("routines.server.missedOne", "Missed because {why}"),
    (
        "routines.server.missedMany",
        "Missed {count} scheduled runs because {why}",
    ),
    (
        "routines.server.missedTooLate",
        "Missed because {why} until more than {hours} hours after its time",
    ),
    (
        "routines.server.part.computerOff",
        "this computer was asleep or OpenMausBot was not running",
    ),
    (
        "routines.server.part.cloudDown",
        "this Cloud was asleep or restarting",
    ),
    (
        "routines.server.part.heldUp",
        "the scheduler was held up starting another run",
    ),
    (
        "routines.server.restored",
        "Not run again: this schedule was restored from a backup made before this run had its turn",
    ),
    (
        "routines.server.restoredMany",
        "Not run again: {count} scheduled runs from before this schedule was restored from a backup",
    ),
    (
        "routines.server.duplicate",
        "Not started: this scheduled run had already started once",
    ),
    (
        "routines.server.wakeRetry",
        "The cloud desktop did not wake, so this run has not started yet. It tries again at {resets}",
    ),
    (
        "routines.server.noWakeRetried",
        "The cloud desktop did not wake, even after more tries, so this run did not start. The next scheduled run tries again.",
    ),
    (
        "routines.server.noWakeRetriedLast",
        "The cloud desktop did not wake, even after more tries, so this run did not start.",
    ),
];

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::js::clean;
    use crate::recorded_errors::{Recorded, real, real_obj};

    fn field(value: &Value) -> LineField {
        match value.as_str().unwrap() {
            "error" => LineField::Error,
            "attention" => LineField::Attention,
            other => panic!("no line field {other}"),
        }
    }

    /// `{ text, codes }` as `JSON.stringify` writes a line: a code that is `undefined` is left out.
    pub(crate) fn line_value(line: &RoutineLine) -> Value {
        let mut codes = Obj::new();
        line.assign_codes(&mut codes);
        clean(&serde_json::json!({ "text": line.text, "codes": codes }))
    }

    pub(crate) fn replay(data: &Recorded) {
        let catalog: Vec<(&str, &str)> = data
            .catalog("routineLine")
            .iter()
            .map(|(key, english)| (key.as_str(), english.as_str().unwrap()))
            .collect();
        assert_eq!(ROUTINE_LINE.to_vec(), catalog, "ROUTINE_LINE, in its order");
        assert_eq!(
            RUN_LINE_MAX as u64,
            data.constants()["RUN_LINE_MAX"].as_u64().unwrap()
        );

        data.cases("routineLine", |args| {
            Some(routine_line(args[0].as_str().unwrap(), real_obj(&args[1]).as_ref()).into())
        });
        data.cases("codedLine", |args| {
            let line = coded_line(
                field(&args[0]),
                args[1].as_str().unwrap(),
                real_obj(&args[2]).as_ref(),
            );
            Some(line_value(&line))
        });
        data.cases("fittedLine", |args| {
            let text = real(&args[2]).and_then(|text| ServerText::from_value(&text));
            let line = fitted_line(field(&args[0]), args[1].as_str().unwrap(), text.as_ref());
            Some(line_value(&line))
        });
    }
}
