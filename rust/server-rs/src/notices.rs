//! A sentence the server words for a person: its English, and the key and values a client words
//! it by in the person's language. Ports of `shared/server-text.ts` (`formatServerText`,
//! `isReferenceParam`), `shared/redact.ts` (`redactParams`) and `server/chat-notices.ts`
//! (`CHAT_NOTICE`, `chatNotice`, `noticeFailure`).
//!
//! A sentence's values are kept as the original keeps them, an object in the order they were
//! given, each a string or a number.
//!
//! Not ported of `server/chat-notices.ts`: `noticeLine`, `noticeSummary`, `noticeTool`,
//! `runtimeNoticeTool` and `failedNoticeTool`, which shape a notice for a chat row or an activity
//! chip. Nothing here makes one.

use std::sync::OnceLock;

use serde_json::Value;

use crate::js::Obj;
use crate::js_text::{Pattern, regex, test, to_string};
use crate::redact::redact_secrets_in_text;

/// `ServerText`: a sentence by its catalog key, with the values of its placeholders.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerText {
    pub key: String,
    pub params: Option<Obj>,
}

impl ServerText {
    /// `{ key, params? }`, as an event carries it.
    pub fn to_value(&self) -> Value {
        let mut out = Obj::new();
        out.insert("key".to_owned(), Value::String(self.key.clone()));
        if let Some(params) = &self.params {
            out.insert("params".to_owned(), Value::Object(params.clone()));
        }
        Value::Object(out)
    }

    /// The same read back; none for what is not one.
    pub fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            key: value.get("key")?.as_str()?.to_owned(),
            params: value.get("params").and_then(Value::as_object).cloned(),
        })
    }
}

/// What a failed turn says: the English, and the sentence it is when the server words it by a key.
/// It is the `{ message, text? }` a `runtime.error` event is spread from.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub message: String,
    pub text: Option<ServerText>,
}

impl Failure {
    /// Words with no key: a client shows them as they are.
    pub fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            text: None,
        }
    }

    /// `{ message, text? }`.
    pub fn to_value(&self) -> Value {
        let mut out = Obj::new();
        out.insert("message".to_owned(), Value::String(self.message.clone()));
        if let Some(text) = &self.text {
            out.insert("text".to_owned(), text.to_value());
        }
        Value::Object(out)
    }
}

/// `Object.hasOwn(CHAT_NOTICE, key) ? CHAT_NOTICE[key] : undefined`.
pub fn chat_notice_template(key: &str) -> Option<&'static str> {
    CHAT_NOTICE
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, english)| *english)
}

/// `isReferenceParam`: only `limit`, `meanwhile` and `why` may name a catalog piece
/// (`chat.notice.part.*`, `routines.server.part.*`) that a client words; every other value is
/// data and is shown as sent.
pub fn is_reference_param(name: &str, value: &Value) -> bool {
    static PART_KEY: OnceLock<Pattern> = OnceLock::new();
    let part =
        PART_KEY.get_or_init(|| regex(r"^(?:chat\.notice|routines\.server)\.part\.\w+$", false));
    matches!(name, "limit" | "meanwhile" | "why")
        && value.as_str().is_some_and(|key| test(part, key))
}

/// `formatServerText`: each `{name}` of the template that `params` holds becomes its value; one
/// it does not hold stays as written.
pub fn format_server_text(template: &str, params: Option<&Obj>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let name_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        let value = (name_len > 0 && after[name_len..].starts_with('}'))
            .then(|| params.and_then(|params| params.get(&after[..name_len])))
            .flatten();
        match value {
            Some(value) => {
                out.push_str(&to_string(value));
                rest = &after[name_len + 1..];
            }
            None if name_len > 0 && after[name_len..].starts_with('}') => {
                out.push_str(&rest[open..open + name_len + 2]);
                rest = &after[name_len + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `redactParams`: a sentence's values are scrubbed like the English they fill, so a secret
/// survives in neither.
pub fn redact_params(params: &Obj) -> Obj {
    params
        .iter()
        .map(|(name, value)| {
            let value = match value {
                Value::String(text) => Value::String(redact_secrets_in_text(text)),
                other => other.clone(),
            };
            (name.clone(), value)
        })
        .collect()
}

/// `chatNotice`: a sentence of the catalog in English. A value that names a piece of the catalog
/// (see [`is_reference_param`]) is said in that piece's English.
///
/// # Panics
///
/// On a key the catalog does not hold. The original's type checker refuses one, and where it is
/// forced past that the original throws.
pub fn chat_notice(key: &str, params: Option<&Obj>) -> String {
    let template = chat_notice_template(key).unwrap_or_else(|| panic!("no chat notice {key}"));
    let words: Option<Obj> = params.map(|params| {
        params
            .iter()
            .map(|(name, value)| {
                let piece = is_reference_param(name, value)
                    .then(|| value.as_str().and_then(chat_notice_template))
                    .flatten();
                let value = piece.map_or_else(
                    || value.clone(),
                    |english| Value::String(english.to_owned()),
                );
                (name.clone(), value)
            })
            .collect()
    });
    format_server_text(template, words.as_ref())
}

/// `noticeFailure`: a failure the catalog words, with its values scrubbed of secrets in the
/// English and in what a client is sent alike.
///
/// # Panics
///
/// As [`chat_notice`].
pub fn notice_failure(key: &str, params: Option<&Obj>) -> Failure {
    let safe = params.map(redact_params);
    Failure {
        message: chat_notice(key, safe.as_ref()),
        text: Some(ServerText {
            key: key.to_owned(),
            params: safe,
        }),
    }
}

/// An object of values, in the order given.
pub fn params<const N: usize>(entries: [(&str, Value); N]) -> Obj {
    entries
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

/// `CHAT_NOTICE` (with `DRIVER_NOTICE`, `server/drivers/driver-notices.ts`): each sentence's English, by its key.
pub const CHAT_NOTICE: [(&str, &str); 173] = [
    (
        "chat.notice.elicitationUrlDeclined",
        "{server} asked you to open a link to continue. OpenMausBot can't open it from here, so the request was declined. Open the link yourself, then ask the bot to try again.",
    ),
    (
        "chat.notice.elicitationUrlDeclinedWithUrl",
        "{server} asked you to open a link to continue: {url}. OpenMausBot can't open it from here, so the request was declined. Open the link yourself, then ask the bot to try again.",
    ),
    (
        "chat.notice.elicitationUrlDeclinedGeneric",
        "An MCP server asked you to open a link to continue. OpenMausBot can't open it from here, so the request was declined. Open the link yourself, then ask the bot to try again.",
    ),
    (
        "chat.notice.elicitationUrlDeclinedGenericWithUrl",
        "An MCP server asked you to open a link to continue: {url}. OpenMausBot can't open it from here, so the request was declined. Open the link yourself, then ask the bot to try again.",
    ),
    (
        "chat.notice.elicitationFormDeclinedOne",
        "{server} asked you to fill in a field. OpenMausBot can't show that form yet, so the request was declined.",
    ),
    (
        "chat.notice.elicitationFormDeclinedMany",
        "{server} asked you to fill in {fields} fields. OpenMausBot can't show that form yet, so the request was declined.",
    ),
    (
        "chat.notice.elicitationFormDeclinedOneMessage",
        "{server} asked you to fill in a field (\"{message}\"). OpenMausBot can't show that form yet, so the request was declined.",
    ),
    (
        "chat.notice.elicitationFormDeclinedManyMessage",
        "{server} asked you to fill in {fields} fields (\"{message}\"). OpenMausBot can't show that form yet, so the request was declined.",
    ),
    (
        "chat.notice.elicitationFormDeclinedGenericOne",
        "An MCP server asked you to fill in a field. OpenMausBot can't show that form yet, so the request was declined.",
    ),
    (
        "chat.notice.elicitationFormDeclinedGenericMany",
        "An MCP server asked you to fill in {fields} fields. OpenMausBot can't show that form yet, so the request was declined.",
    ),
    (
        "chat.notice.elicitationFormDeclinedGenericOneMessage",
        "An MCP server asked you to fill in a field (\"{message}\"). OpenMausBot can't show that form yet, so the request was declined.",
    ),
    (
        "chat.notice.elicitationFormDeclinedGenericManyMessage",
        "An MCP server asked you to fill in {fields} fields (\"{message}\"). OpenMausBot can't show that form yet, so the request was declined.",
    ),
    (
        "chat.notice.elicitationContinue",
        "{server} asks to continue",
    ),
    (
        "chat.notice.elicitationContinueGeneric",
        "An MCP server asks to continue",
    ),
    (
        "chat.notice.elicitationMessageGeneric",
        "An MCP server: {message}",
    ),
    ("chat.notice.appAccessRequested", "App access requested"),
    (
        "chat.notice.codexModelUnavailable",
        "This model isn't available on your ChatGPT plan, so it's now hidden from this account's model list. Pick another model.",
    ),
    (
        "chat.notice.codexElicitationDeclined",
        "{server} asked for input OpenMausBot can't show yet, so the request was declined.",
    ),
    (
        "chat.notice.codexElicitationDeclinedGeneric",
        "An MCP server asked for input OpenMausBot can't show yet, so the request was declined.",
    ),
    (
        "chat.notice.usageLimitResets",
        "This {provider} account has reached its usage limit{detail}, which resets {resets}. Until then, switch this bot to another AI.",
    ),
    (
        "chat.notice.restartInterrupted",
        "turn interrupted — OpenMausBot restarted",
    ),
    (
        "chat.notice.resumingAfterRestart",
        "Resuming after a restart",
    ),
    (
        "chat.notice.cutOffByRestart",
        "{name} was cut off by a restart; resuming",
    ),
    (
        "chat.notice.stalled",
        "no activity for {minutes} minutes — the turn was stopped",
    ),
    (
        "chat.notice.stalledCommand",
        "the command `{command}` ran for {minutes} minutes without finishing and looks stuck — the turn was stopped",
    ),
    (
        "chat.notice.unattendedTooLong",
        "this turn had nobody waiting on it and worked for {minutes} minutes, its limit — the turn was stopped",
    ),
    (
        "chat.notice.unattendedRequests",
        "this turn had nobody waiting on it and made {count} requests to its AI, its limit — the turn was stopped",
    ),
    (
        "chat.notice.unattendedDenied",
        "this turn had nobody waiting on it and {count} of its permission requests were denied or went unanswered — the turn was stopped",
    ),
    (
        "chat.notice.engineExited",
        "the process running this turn's AI ended — the turn was stopped",
    ),
    (
        "chat.notice.followupInterrupted",
        "Queued follow-up interrupted by restart or restore — it may have already run. Review the result before sending it again.",
    ),
    (
        "chat.notice.usageLimit",
        "This {provider} account has reached its usage limit{detail}. Wait for it to reset, or switch this bot to another AI.",
    ),
    (
        "chat.notice.claudeExtraUsage",
        "Claude refused this turn because this model runs on extra usage for your account, and those credits are used up. Your plan's own usage is not affected: switch this bot to a model your plan includes, or add extra usage in your Claude account.",
    ),
    (
        "chat.notice.claudeLimitResets",
        "This Claude account has reached its {limit}, which resets {resets}. Until then, {meanwhile}.",
    ),
    (
        "chat.notice.claudeLimitSaid",
        "This Claude account has reached its {limit} (Claude says: \"{said}\"). For now, {meanwhile}.",
    ),
    (
        "chat.notice.claudeLimit",
        "This Claude account has reached its {limit}. For now, {meanwhile}.",
    ),
    ("chat.notice.part.fiveHourLimit", "5-hour limit"),
    ("chat.notice.part.weeklyLimit", "weekly limit"),
    ("chat.notice.part.weeklyOpusLimit", "weekly Opus limit"),
    ("chat.notice.part.weeklySonnetLimit", "weekly Sonnet limit"),
    ("chat.notice.part.usageLimit", "usage limit"),
    (
        "chat.notice.part.computerToolsTookTooLong",
        "they took too long to start",
    ),
    (
        "chat.notice.part.computerToolsHelperStopped",
        "their helper stopped",
    ),
    (
        "chat.notice.part.computerToolsHelperFailed",
        "their helper did not answer properly",
    ),
    (
        "chat.notice.part.chooseModel",
        "choose another model for this bot",
    ),
    (
        "chat.notice.part.switchAccount",
        "switch this bot to another AI or Claude account",
    ),
    (
        "chat.notice.webhookHome",
        "I'm back on this computer, so my webhook \"{name}\" has an address here again. Open Automations, choose Copy address on \"{name}\", and paste it into the app that sends to it.",
    ),
    (
        "chat.notice.acpRestarted",
        "{provider} was restarted because a session sharing its process ignored Stop",
    ),
    (
        "chat.notice.acpStopFailed",
        "{provider} ignored Stop and its process could not be ended",
    ),
    (
        "chat.notice.toolCount",
        "{provider} refused this turn because this model takes at most {limit} tools and this bot offers more, even with its tool lists trimmed, so nothing ran. Turn off some of this bot's apps or MCP servers, or switch the bot to another model.",
    ),
    (
        "chat.notice.toolCountUnknown",
        "{provider} refused this turn because this model takes at most a limited number of tools and this bot offers more, even with its tool lists trimmed, so nothing ran. Turn off some of this bot's apps or MCP servers, or switch the bot to another model.",
    ),
    (
        "chat.notice.modelNoRoute",
        "{provider} can't use the model {model} here, so choose another model for this bot.",
    ),
    (
        "chat.notice.modelNoRouteUnnamed",
        "{provider} can't use this bot's model here, so choose another model for this bot.",
    ),
    (
        "chat.notice.goalRetry",
        "{name}'s turn did not settle ({why}) — retrying once.",
    ),
    ("chat.notice.part.providerFailed", "provider failed"),
    ("chat.notice.part.dispatchFailed", "dispatch failed"),
    ("chat.notice.part.goalStalled", "stalled"),
    ("chat.notice.part.goalTimedOut", "timed out"),
    (
        "chat.notice.goalWaiting",
        "{name} is finishing what it is doing. This goal will continue when it is free.",
    ),
    (
        "chat.notice.goalBusyOne",
        "{name} stayed busy for {minutes} minute",
    ),
    (
        "chat.notice.goalBusyMany",
        "{name} stayed busy for {minutes} minutes",
    ),
    (
        "chat.notice.goalBusyOneAgain",
        "{name} stayed busy for {minutes} minute — send the goal again when they are free.",
    ),
    (
        "chat.notice.goalBusyManyAgain",
        "{name} stayed busy for {minutes} minutes — send the goal again when they are free.",
    ),
    (
        "chat.notice.goalWorking",
        "{name} is working on turn {turn} of {max}.",
    ),
    (
        "chat.notice.goalEnded",
        "The goal run ended before the bot reported an outcome.",
    ),
    (
        "chat.notice.teammateWorking",
        "Stopped here — {name} is still working; open to stop it too",
    ),
    (
        "chat.notice.unknownTeammateWorking",
        "Stopped here — A teammate is still working; open to stop it too",
    ),
    ("chat.notice.approve", "Approve: {what}"),
    (
        "chat.notice.exportedGoal.working",
        "{before}[Goal: working]{content}",
    ),
    (
        "chat.notice.exportedGoal.completed",
        "{before}[Goal: completed]{content}",
    ),
    (
        "chat.notice.exportedGoal.needs-input",
        "{before}[Goal: needs-input]{content}",
    ),
    (
        "chat.notice.exportedGoal.blocked",
        "{before}[Goal: blocked]{content}",
    ),
    (
        "chat.notice.exportedGoal.limit-reached",
        "{before}[Goal: limit-reached]{content}",
    ),
    (
        "chat.notice.exportedGoal.paused",
        "{before}[Goal: paused]{content}",
    ),
    (
        "chat.notice.exportedGoal.stopped",
        "{before}[Goal: stopped]{content}",
    ),
    (
        "chat.notice.exportedGoal.failed",
        "{before}[Goal: failed]{content}",
    ),
    ("chat.notice.phone.notOwner", "not the owner's own turn"),
    (
        "chat.notice.phone.noPhone",
        "no phone paired with its apps allowed",
    ),
    ("chat.notice.phone.allowed", "allowed {tool}"),
    (
        "chat.notice.phone.denied.calendar",
        "Calendar is not allowed on the phone",
    ),
    (
        "chat.notice.phone.denied.reminders",
        "Reminders is not allowed on the phone",
    ),
    (
        "chat.notice.phone.denied.contacts",
        "Contacts is not allowed on the phone",
    ),
    (
        "chat.notice.phone.denied.location",
        "Location is not allowed on the phone",
    ),
    (
        "chat.notice.phone.denied.home",
        "Home is not allowed on the phone",
    ),
    (
        "chat.notice.phone.denied.messages",
        "Messages is not allowed on the phone",
    ),
    (
        "chat.notice.phone.write.PHONE_CREATE_EVENT",
        "Create event on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_UPDATE_EVENT",
        "Update event on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_DELETE_EVENT",
        "Delete event on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_RESPOND_TO_INVITE",
        "Respond to invite on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_CREATE_REMINDER",
        "Create reminder on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_UPDATE_REMINDER",
        "Update reminder on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_COMPLETE_REMINDER",
        "Complete reminder on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_DELETE_REMINDER",
        "Delete reminder on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_CREATE_CONTACT",
        "Create contact on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_UPDATE_CONTACT",
        "Update contact on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_SET_ACCESSORY",
        "Set accessory on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_RUN_SCENE",
        "Run scene on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_SEND_MESSAGE",
        "Send message on {phone}",
    ),
    (
        "chat.notice.phone.write.PHONE_SEND_WHATSAPP",
        "Send whatsapp on {phone}",
    ),
    (
        "chat.notice.acpEmpty",
        "{provider} finished without replying.",
    ),
    (
        "chat.notice.acpEndedAfterTools",
        "{provider} thought right past the last tool, then finished the turn without a last reply. Ask it to continue or summarize what it did.",
    ),
    (
        "chat.notice.acpNoReason",
        "{provider} stopped without saying why.",
    ),
    (
        "chat.notice.acpNodeTooOld",
        "{provider} needs Node.js {needed} or newer, but this computer has Node.js {found}. Update Node.js from nodejs.org, then send your message again.",
    ),
    (
        "chat.notice.acpMcpAppsFailed",
        "Connected apps couldn't be set up, so {provider} couldn't start this reply. Try again, or switch this bot to another AI.",
    ),
    (
        "chat.notice.acpMcpServerFailed",
        "The \"{server}\" MCP server couldn't be set up, so {provider} couldn't start this reply. Try again, or switch this bot to another AI.",
    ),
    (
        "chat.notice.stop.refusal",
        "{provider} refused to go on with this request (stop reason: {reason}). Try again, reword the request, or switch this bot to another AI.",
    ),
    (
        "chat.notice.stop.refusalGeneric",
        "The AI refused to go on with this request (stop reason: {reason}). Try again, reword the request, or switch this bot to another AI.",
    ),
    (
        "chat.notice.stop.maxTokens",
        "{provider}'s reply reached its maximum length before it finished (stop reason: {reason}). Ask it to continue, or ask for a shorter answer.",
    ),
    (
        "chat.notice.stop.maxTokensGeneric",
        "The AI's reply reached its maximum length before it finished (stop reason: {reason}). Ask it to continue, or ask for a shorter answer.",
    ),
    (
        "chat.notice.stop.maxRequests",
        "The turn made as many model requests as one turn may before it finished (stop reason: {reason}). Ask it to carry on from where it stopped, or split the task.",
    ),
    (
        "chat.notice.unaskedStop",
        "The AI's request was cut off before it finished, and nobody stopped it (it said only \"{said}\"). Send the message again to try once more.",
    ),
    (
        "chat.notice.piSessionSlow",
        "Pi is taking longer than usual to start this conversation's session. The turn goes on when Pi answers. Press Stop to cancel it.",
    ),
    (
        "chat.notice.unreadMessage",
        "This turn ended before the model read a message sent while it ran. Send that message again.",
    ),
    (
        "chat.notice.codexUnsupportedOne",
        "Codex could not run the tool {tools} (\"unsupported call\"): the AI provider sent the call back without the tool's app name, so it never reached the tool. Pick a model for this bot whose provider handles tool calls fully.",
    ),
    (
        "chat.notice.codexUnsupportedMany",
        "Codex could not run the tools {tools} (\"unsupported call\"): the AI provider sent the call back without the tool's app name, so it never reached the tool. Pick a model for this bot whose provider handles tool calls fully.",
    ),
    (
        "chat.notice.codexUnsupportedMore",
        "Codex could not run the tools {tools} and {count} more (\"unsupported call\"): the AI provider sent the call back without the tool's app name, so it never reached the tool. Pick a model for this bot whose provider handles tool calls fully.",
    ),
    (
        "chat.notice.copilotAccountRefused",
        "GitHub Copilot refused this request for the signed-in account. Check its Copilot plan and premium request allowance, then try again.",
    ),
    (
        "chat.notice.commandCodeAccountRefused",
        "Command Code refused this request for the signed-in account. Check its plan and credits on commandcode.ai, then try again.",
    ),
    (
        "chat.notice.kiroAccountRefused",
        "Kiro refused this request for the signed-in account. Check its Kiro plan and credits, then try again.",
    ),
    (
        "chat.notice.devinAccountRefused",
        "Devin refused this request for the signed-in account. Check its Devin plan and credits, then try again.",
    ),
    (
        "chat.notice.acpQuietUsageLimit",
        "{name} reached a usage limit{said} and is waiting it out without replying, so this turn was stopped.",
    ),
    (
        "chat.notice.acpQuietStuck",
        "{name} sent nothing for {quiet} with no tool running, no open request to its model and no CPU use, so the turn was stopped as stuck. Send the message again to retry.",
    ),
    (
        "chat.notice.acpModelRequestFailed",
        "{name}'s model request failed: \"{message}\" {name} may retry or stop; no reply for {quiet} so far.",
    ),
    (
        "chat.notice.acpModelFallback",
        "{displayName} no longer offers {wanted}, so this conversation uses {fallback}. Choose another model for this bot to stop seeing this.",
    ),
    (
        "chat.notice.codexActionMayHaveRun",
        "{message} A tool action may have run. Check its effects before trying again.",
    ),
    (
        "chat.notice.modelServerStoppedAnswering",
        "The model server at {host} stopped answering, so the reply was stopped.",
    ),
    (
        "chat.notice.piModelNotConfirmed",
        "Pi did not confirm the selected model",
    ),
    (
        "chat.notice.waitingApprovalElsewhere",
        "Waiting on your approval in @{name}",
    ),
    (
        "chat.notice.waitingAnswerElsewhere",
        "Waiting on your answer in @{name}",
    ),
    (
        "chat.notice.teammateNeedsInput",
        "{name} needs your input: {question}",
    ),
    (
        "chat.notice.waitingPasswordElsewhere",
        "Waiting on your {label} in @{name}",
    ),
    (
        "chat.notice.waitingSignInElsewhere",
        "Waiting on you to sign in to {label} in @{name}",
    ),
    (
        "chat.notice.waitingConnectElsewhere",
        "Waiting on you to connect {label} in @{name}",
    ),
    (
        "chat.notice.waitingReviewElsewhere",
        "Waiting on your review in @{name}",
    ),
    (
        "chat.notice.relayCouldNotContinue",
        "this conversation could not carry on — {error}",
    ),
    ("chat.notice.engineSignedOut", "{name} is signed out."),
    (
        "chat.notice.failoverSignedInAgain",
        "{engine} is signed in again, so this conversation is back on {engine}.",
    ),
    (
        "chat.notice.failoverSignedOut",
        "{from} is signed out, so {to} took over.",
    ),
    (
        "chat.notice.backupCardWaiting",
        "switched to {name}. Your request waits on a card above and continues on {name} once you act on it.",
    ),
    (
        "chat.notice.backupRequestUnderWay",
        "switched to {name}. Your request is still under way here and continues on {name}.",
    ),
    (
        "chat.notice.backupConversationBusy",
        "switched to {name}. This conversation is working, so your message was not sent again.",
    ),
    (
        "chat.notice.backupQuestionWaiting",
        "switched to {name}. A teammate's question is waiting for your answer in this conversation, so your message was not sent again. Answer it, then send your message again.",
    ),
    (
        "chat.notice.backupMessageMissing",
        "switched to {name}, but your message could not be found to send again. Send it again.",
    ),
    (
        "chat.notice.backupAlreadyRan",
        "switched to {name}. Part of your request had already run, so it was not sent again. Send what is still to do.",
    ),
    (
        "chat.notice.backupContinuingLimit",
        "continuing on {name} after hitting the usage limit",
    ),
    (
        "chat.notice.backupContinuingSignedOut",
        "continuing on {name} while {engine} is signed out",
    ),
    (
        "chat.notice.backupCouldNotContinue",
        "could not continue on {name}: {error}",
    ),
    (
        "chat.notice.waitDone.urlContains",
        "{label}: done. {url} now says “{text}”.",
    ),
    (
        "chat.notice.waitDone.urlMissing",
        "{label}: done. {url} no longer says “{text}”.",
    ),
    (
        "chat.notice.waitDone.fileExists",
        "{label}: done. {path} is there now.",
    ),
    (
        "chat.notice.waitDone.fileMissing",
        "{label}: done. {path} is gone.",
    ),
    (
        "chat.notice.waitDone.fileChanged",
        "{label}: done. {path} changed.",
    ),
    (
        "chat.notice.waitDone.processRunning",
        "{label}: done. {process} is running.",
    ),
    (
        "chat.notice.waitDone.processGone",
        "{label}: done. {process} stopped.",
    ),
    (
        "chat.notice.waitDone.botIdle",
        "{label}: done. {botName} finished.",
    ),
    (
        "chat.notice.waitBotGone",
        "Stopped waiting for {label}: {botName} no longer exists.",
    ),
    (
        "chat.notice.waitExpiredOne",
        "Stopped waiting for {label} after {hours} hour.",
    ),
    (
        "chat.notice.waitExpiredMany",
        "Stopped waiting for {label} after {hours} hours.",
    ),
    (
        "chat.notice.computerDesktopOnly",
        "Only the OpenMausBot app on this computer can let a bot use it. Open the app here, or let the bot work in its own browser or on a cloud desktop instead.",
    ),
    (
        "chat.notice.computerPermissionsThenRestart",
        "OpenMausBot can't use this computer yet — make sure OpenMausBot has the permissions it asks for, then restart it",
    ),
    (
        "chat.notice.computerNotReadyDetail",
        "OpenMausBot can't use this computer yet — {reason}",
    ),
    (
        "chat.notice.computerToolsDidNotStart",
        "The tools for this computer did not start this time ({why}). Send your message again in a moment.",
    ),
    (
        "chat.notice.computerToolsStillNotStarting",
        "The tools for this computer are still not starting.",
    ),
    (
        "chat.notice.computerNotReadyMacPermission",
        "OpenMausBot can't use this computer yet — {reason}. Relaunch OpenMausBot after granting the missing macOS permission.",
    ),
    (
        "chat.notice.computerSystemUnsupported",
        "bots can't use this computer on this system — choose another place for this bot to work",
    ),
    (
        "chat.notice.computerAiUnsupported",
        "this bot's AI can't use this computer — pick another AI for this bot, or choose another place for it to work",
    ),
    (
        "chat.notice.memoryReclaimedBrowser",
        "Ran out of room, so I closed the browser to keep everything else running.",
    ),
    (
        "chat.notice.memoryReclaimedTask",
        "Ran out of room, so I stopped this task to keep everything else running.",
    ),
    (
        "chat.notice.botMemoryCap",
        "{bot} used more memory than this computer allows for one bot ({used} MB of {cap} MB) while memory was running short, so I stopped this task to keep the other bots running. Send the message again to start over; if it keeps happening, give this task less to do at once, or give this computer more memory.",
    ),
    (
        "chat.notice.memoryReclaimedBrowserDetail",
        "Ran out of room, so I closed the browser to keep everything else running. ({detail})",
    ),
    (
        "chat.notice.memoryReclaimedTaskDetail",
        "Ran out of room, so I stopped this task to keep everything else running. ({detail})",
    ),
    (
        "chat.notice.memoryReclaimedOnly",
        "Ran out of room, so I stopped this task to keep everything here from freezing.",
    ),
    (
        "chat.notice.memoryReclaimedOnlyDetail",
        "Ran out of room, so I stopped this task to keep everything here from freezing. ({detail})",
    ),
    (
        "chat.notice.outOfProcesses",
        "There is no room to start another program ({code}), so this task could not run. Nothing was sent to the AI. It starts again by itself when there is room.",
    ),
];

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::recorded_errors::{Recorded, real_obj};

    pub(crate) fn replay(data: &Recorded) {
        let catalog: Vec<(&str, &str)> = data
            .catalog("chatNotice")
            .iter()
            .map(|(key, english)| (key.as_str(), english.as_str().unwrap()))
            .collect();
        assert_eq!(CHAT_NOTICE.to_vec(), catalog, "CHAT_NOTICE, in its order");

        data.cases("chatNotice", |args| {
            Some(chat_notice(args[0].as_str().unwrap(), real_obj(&args[1]).as_ref()).into())
        });
        data.cases("noticeFailure", |args| {
            Some(notice_failure(args[0].as_str().unwrap(), real_obj(&args[1]).as_ref()).to_value())
        });
        data.cases("formatServerText", |args| {
            Some(format_server_text(args[0].as_str().unwrap(), real_obj(&args[1]).as_ref()).into())
        });
        data.cases("isReferenceParam", |args| {
            Some(is_reference_param(args[0].as_str().unwrap(), &args[1]).into())
        });
        data.cases("redactParams", |args| {
            Some(Value::Object(redact_params(&real_obj(&args[0]).unwrap())))
        });
    }
}
