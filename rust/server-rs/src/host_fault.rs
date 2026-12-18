//! A failure whose cause is this server, one of its tool servers or a sign-in, not the AI's work
//! (`server/host-fault.ts`): starting the same work again meets it again and spends the person's
//! AI budget for nothing. With it, `outOfProcesses` and `namesOwnCause` of
//! `server/process-shortage.ts`, which read the same words.
//!
//! # What kinds there are
//!
//! [`host_fault_of`] reads a failure's own words into one [`HostFault`], the first of:
//!
//! | Fault | Words | A second start |
//! | --- | --- | --- |
//! | `bot_memory` | the bot used more memory than one bot is allowed | meets it again |
//! | `process_start` | no process or thread could start (EAGAIN, EMFILE, ENFILE, open files) | meets it again |
//! | `disk_full` | no space, a disk quota | meets it again |
//! | `out_of_room` | no memory, an engine killed or silent from its start | may pass: the admission holds it until there is room |
//! | `tool_server` | an MCP server that did not start, died or needs its own sign-in | meets it again |
//! | `signed_out` | the engine's own words for a sign-in it needs, or the stop reason `auth_required` | meets it again |
//!
//! An engine that exited before its result ("claude exited 1 before result: …") names a tool
//! server or a sign-in only in its head: its stderr tail may merely mention one.
//!
//! Not ported of `server/process-shortage.ts`: `shortageCode`, which reads Node's error object for
//! a refused spawn.

use crate::engine_errors::engine_failure_kind_of;
use crate::js_text::{pattern, test};
use crate::retry::{FailureInput, Reason, classify_error};

/// `HostFault`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostFault {
    ProcessStart,
    OutOfRoom,
    DiskFull,
    ToolServer,
    SignedOut,
    BotMemory,
}

impl HostFault {
    pub const ALL: [Self; 6] = [
        Self::ProcessStart,
        Self::OutOfRoom,
        Self::DiskFull,
        Self::ToolServer,
        Self::SignedOut,
        Self::BotMemory,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProcessStart => "process_start",
            Self::OutOfRoom => "out_of_room",
            Self::DiskFull => "disk_full",
            Self::ToolServer => "tool_server",
            Self::SignedOut => "signed_out",
            Self::BotMemory => "bot_memory",
        }
    }

    /// `HOST_FAULT_WHY`: the fault in the words a model is given, to follow "because".
    pub fn why(self) -> &'static str {
        match self {
            Self::ProcessStart => "this server could not start another process",
            Self::OutOfRoom => "this server ran out of room for the AI's engine",
            Self::DiskFull => "this server's disk is full",
            Self::ToolServer => "one of its tool servers is not running or not signed in",
            Self::SignedOut => "its AI is signed out",
            Self::BotMemory => "it used more memory than this computer allows for one bot",
        }
    }
}

// An engine that started but could not start its own threads, which counts against the same pids
// limit: grok's tokio runtime, Rust's "failed to spawn thread", glibc's and Go's pthread_create.
const THREAD_START: &str = concat!(
    r"\bblocking pool pre-warm stalled\b",
    r"|\b(?:failed to start tokio runtime|failed to (?:spawn|create) (?:a |new )?(?:OS )?thread|pthread_create)\b[^\n]*",
    r"(?:\bresource temporarily unavailable\b|\bos error 11\b|\berrno=11\b|\bEAGAIN\b|\bWouldBlock\b)",
);
pattern!(thread_start, THREAD_START, true);
pattern!(
    process_start,
    &[
        r"\b(?:posix_)?spawn(?:Sync)?\b[^\n]*\b(?:EAGAIN|EMFILE|ENFILE)\b|\b(?:EAGAIN|EMFILE|ENFILE)\b[^\n]*\b(?:posix_)?spawn\b",
        r"|\bfork\b[^\n]*\bresource temporarily unavailable\b|\btoo many open files\b",
        r"|^There is no room to start another program \((?:EAGAIN|EMFILE|ENFILE)\)|",
        THREAD_START,
    ]
    .concat(),
    true
);
pattern!(
    out_of_room,
    concat!(
        r"\bENOMEM\b|\bcannot allocate memory\b|^There is no room to start another program \(ENOMEM\)",
        r"|^Ran out of room, so I (?:closed the browser|stopped this task)\b|\bran out of memory\b|\bout of memory\b|\bOOM[- ]kill",
        r"|\bexited null\b|\bexited 137\b|\(signal SIGKILL\)|\bkilled by (?:the kernel|signal SIGKILL)\b",
        r"|\b(?:never sent|sent nothing|did not send) (?:its|a|any) first (?:frame|event|output|message)\b",
    ),
    true
);
// bot-memory-cap.ts's own line (chat.notice.botMemoryCap), after the bot's name.
pattern!(
    bot_memory,
    r"\bused more memory than this computer allows for one bot\b",
    true
);
pattern!(
    disk_full,
    r"\bno space left on device\b|\bENOSPC\b|\bdisk quota exceeded\b|\bEDQUOT\b",
    true
);
pattern!(
    tool_server,
    concat!(
        r"\bMCP server\b[^\n]*\b(?:could not start|couldn't be set up|failed to start|exited|input closed|stdin (?:is )?closed|is not connected|session expired|needs (?:a sign-in|authentication)|refused the sign-in)\b",
        r"|\bMCP startup timed out\b|\bMCP session closed\b|\bCould not reach this MCP server\b",
    ),
    true
);
// The engine's own words for a sign-in it needs. A 401 or "forbidden" anywhere else (a tool's
// answer, a routine's name) is not a sign-in.
pattern!(
    signed_out,
    concat!(
        r"\bnot logged in\b|\bplease run /login\b|\blogged out\b|\bauthentication_error\b|\binvalid (?:api key|x-api-key|bearer token)\b",
        r"|\bmissing bearer\b|\bauthentication required\b|\bOAuth token (?:has )?expired\b|(?:^API Error:? |\bHTTP |\(status |\bunexpected status |\bstatus code:? )401\b",
    ),
    true
);
// An engine that exited before its result: its stderr tail follows the colon.
pattern!(
    engine_exit,
    r"^([\w.-]+ exited (?:-?\d+|null)(?: \(signal \w+\))? before [\w/]+)[:;]",
    false
);

/// `threadsRefused`: whether a line an engine wrote says it could not start its threads for want
/// of room (the pids limit or RLIMIT_NPROC), as a refused spawn's EAGAIN does.
pub fn threads_refused(line: &str) -> bool {
    test(thread_start(), line)
}

/// `hostFaultOf`: which such fault a failure's own words name; none for anything else, the AI's
/// own errors and its provider's among them. Classify the system's failure text and stop reason
/// only: never a name, a request or a model's reply.
pub fn host_fault_of(failure: &str, stop_reason: Option<&str>) -> Option<HostFault> {
    if test(bot_memory(), failure) {
        return Some(HostFault::BotMemory);
    }
    if test(process_start(), failure) {
        return Some(HostFault::ProcessStart);
    }
    if test(disk_full(), failure) {
        return Some(HostFault::DiskFull);
    }
    if test(out_of_room(), failure) {
        return Some(HostFault::OutOfRoom);
    }
    let head = engine_exit()
        .find(failure)
        .and_then(|found| found.get(1))
        .unwrap_or(failure);
    if test(tool_server(), head) {
        return Some(HostFault::ToolServer);
    }
    if stop_reason == Some("auth_required") || test(signed_out(), head) {
        return Some(HostFault::SignedOut);
    }
    None
}

/// `retryCannotFix`: whether starting the same work again soon meets the fault again. An engine
/// stopped for room is the exception: the memory and process admission holds its next start until
/// there is room, so that start may pass.
pub fn retry_cannot_fix(fault: HostFault) -> bool {
    fault != HostFault::OutOfRoom
}

// chat.notice.outOfProcesses's own words, and Node's error for a spawn it was refused, as a
// failure's first line.
pattern!(
    no_room_notice,
    r"^There is no room to start another program \((?:EAGAIN|EMFILE|ENFILE|ENOMEM)\)",
    false
);
pattern!(
    spawn_refused,
    r"^(?:Error: )?(?:spawn failed: )?(?:posix_)?spawn(?:Sync)?\b[^\n]*\b(?:EAGAIN|EMFILE|ENFILE|ENOMEM)\b",
    false
);

/// `outOfProcesses`: whether a failed turn's cause is the server's own refused spawn: the server's
/// notice for it or Node's spawn error at the head of the failure. Never an engine that exited on
/// its own, whatever its stderr tail says.
pub fn out_of_processes(cause: &str) -> bool {
    test(no_room_notice(), cause) || test(spawn_refused(), cause)
}

/// `namesOwnCause`: whether a failure names its own cause (a usage limit, a sign-in, the
/// provider's refusal, a tool server, a full disk, a bot's memory cap): it is never relabelled as
/// the server's shortage, though one was seen during the same turn.
pub fn names_own_cause(failure: &str) -> bool {
    if engine_failure_kind_of(failure).is_some()
        || matches!(
            classify_error(&FailureInput::Text(failure), false).reason,
            Reason::Auth | Reason::Quota | Reason::UnknownModel | Reason::ProviderSafety
        )
    {
        return true;
    }
    matches!(
        host_fault_of(failure, None),
        Some(
            HostFault::SignedOut
                | HostFault::ToolServer
                | HostFault::DiskFull
                | HostFault::BotMemory
        )
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::recorded_errors::{Recorded, opt_str};
    use serde_json::Value;

    fn fault_value(fault: Option<HostFault>) -> Value {
        fault.map_or(Value::Null, |fault| fault.as_str().into())
    }

    pub(crate) fn replay(data: &Recorded) {
        let why = data.constants()["HOST_FAULT_WHY"].as_object().unwrap();
        assert_eq!(
            HostFault::ALL
                .map(|fault| (fault.as_str(), fault.why()))
                .to_vec(),
            why.iter()
                .map(|(fault, words)| (fault.as_str(), words.as_str().unwrap()))
                .collect::<Vec<_>>(),
            "HOST_FAULT_WHY, in its order"
        );

        data.by_text("hostFaultOf", |text| fault_value(host_fault_of(text, None)));
        data.by_text("hostFaultOfAuthRequired", |text| {
            fault_value(host_fault_of(text, Some("auth_required")))
        });
        data.by_text("threadsRefused", |text| threads_refused(text).into());
        data.by_text("outOfProcesses", |text| out_of_processes(text).into());
        data.by_text("namesOwnCause", |text| names_own_cause(text).into());
        data.cases("hostFaultOf", |args| {
            Some(fault_value(host_fault_of(
                args[0].as_str().unwrap(),
                opt_str(&args[1]),
            )))
        });
        data.cases("retryCannotFix", |args| {
            let fault = HostFault::ALL
                .into_iter()
                .find(|fault| fault.as_str() == args[0].as_str().unwrap())
                .unwrap();
            Some(retry_cannot_fix(fault).into())
        });
    }
}
