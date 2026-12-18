//! What the webhook and app-event managers ask of the server, answered from the Rust store
//! (`server/index.ts:9353-9371`, `server/host/webhook-room-deps.ts`), and where the server keeps
//! them.

use std::path::Path;
use std::sync::{MutexGuard, PoisonError};

use serde_json::{Value, json};

use super::ingress::IngressStatus;
use super::{BotState, Refusal, WebhookManager};
use crate::app_triggers::AppTriggers;
use crate::check_backs::CheckBacks;
use crate::js::{self, Obj, get_str};
use crate::store::Store;
use crate::turn::App;

/// `ROOM_GONE` (`server/host/webhook-room-deps.ts:28`).
const ROOM_GONE: &str = "The room this webhook posts to no longer exists. Point the webhook at another room, or delete it.";

/// The store a webhook or an app event acts on, while the caller holds it.
pub struct StoreHost<'a> {
    store: &'a mut Store,
    data_dir: &'a Path,
}

impl StoreHost<'_> {
    fn routine_runs(&self) -> bool {
        self.data_dir.join("routines.json").exists()
    }
}

impl super::Host for StoreHost<'_> {
    fn now(&self) -> i64 {
        js::now_ms()
    }

    /// `unattendedDispatchState`: a bot that is not here, or a stand-in whose bot lives in another
    /// place (`home`), is missing.
    fn bot_state(&self, bot_id: &str) -> BotState {
        match self.store.bot(bot_id) {
            Some(bot) if !js::truthy(bot.get("home")) => BotState::Present,
            _ => BotState::Missing,
        }
    }

    /// `roomMember`: a place this port opens has no rooms, so a room is gone once its bot is here.
    fn room_member(&self, bot_id: &str, _group_id: &str) -> Result<(), Refusal> {
        match self.store.bot(bot_id) {
            Some(bot) if !js::truthy(bot.get("hidden")) => {
                Err(Refusal::Status(404, ROOM_GONE.to_owned()))
            }
            _ => Err(Refusal::Status(
                404,
                "The assigned MAUS no longer exists".to_owned(),
            )),
        }
    }

    fn emit(&mut self, frame: Value) {
        self.store.broadcast(frame);
    }

    fn routine_runs_kept(&self) -> bool {
        self.routine_runs()
    }

    /// `resolvePostThread(trigger, false)`: the webhook's own thread while it is there, else a new
    /// "Updates" task.
    fn post_thread(&mut self, trigger: &Obj) -> Result<Option<String>, String> {
        let bot_id = get_str(trigger, "botId").unwrap_or("");
        if let Some(thread) =
            get_str(trigger, "resultsThreadId").filter(|thread| !thread.is_empty())
            && self.store.task_by_thread(bot_id, thread).is_some()
        {
            return Ok(Some(thread.to_owned()));
        }
        Ok(self
            .store
            .create_task(bot_id, Some("Updates"), false, None)?
            .and_then(|task| get_str(&task, "threadId").map(str::to_owned)))
    }

    /// `post(botId, threadId, text)`: a bot line marked as a webhook's, and the task unread.
    fn post(&mut self, bot_id: &str, thread_id: &str, text: &str) -> Result<(), String> {
        if self.store.bot(bot_id).is_none() {
            return Ok(());
        }
        self.store.append_message(
            thread_id,
            js::obj(json!({ "role": "bot", "kind": "text", "text": text, "webhookPost": true })),
        )?;
        self.store
            .patch_task(bot_id, thread_id, &js::obj(json!({ "unread": true })))
    }
}

impl crate::app_triggers::Host for StoreHost<'_> {
    fn now(&self) -> i64 {
        js::now_ms()
    }

    fn emit(&mut self, frame: Value) {
        self.store.broadcast(frame);
    }

    fn routine_runs_kept(&self) -> bool {
        self.routine_runs()
    }
}

impl App {
    /// Taken after `store`, never before it.
    pub(crate) fn webhooks(&self) -> MutexGuard<'_, WebhookManager> {
        self.webhooks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Taken after `store`, never before it.
    pub(crate) fn app_triggers(&self) -> MutexGuard<'_, AppTriggers> {
        self.app_triggers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Taken after `store`, never before it.
    pub(crate) fn check_backs(&self) -> MutexGuard<'_, CheckBacks> {
        self.check_backs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// `auditHook(id)` (`server/index.ts:1235`): the webhook as listed, for the admin activity log.
    pub fn audit_webhook(&self, id: &str) -> Option<Obj> {
        self.webhooks()
            .list()
            .into_iter()
            .find(|hook| get_str(hook, "id") == Some(id))
    }

    /// `webhookIngressStatus()`.
    pub fn webhook_ingress(&self) -> IngressStatus {
        self.webhook_ingress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// What the receiver's listener came to, set once by the front door before it listens.
    pub fn set_webhook_ingress(&self, status: IngressStatus) {
        *self
            .webhook_ingress
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = status;
    }

    /// Why removing a bot's automations with it is not ported here: an app automation whose copy
    /// the connected-apps service holds.
    pub(crate) fn automations_removal_not_ported(&self, bot_id: &str) -> Option<String> {
        let triggers = self.app_triggers();
        (triggers.holds_bot(bot_id)
            && matches!(triggers.service(), crate::app_triggers::Service::Managed))
        .then(|| {
            "removing a deleted bot's app automations from the connected-apps service".to_owned()
        })
    }

    /// `removeFor(botId)` (`server/bot-automations.ts:21-29`) for what this port keeps: the bot's
    /// webhooks, for good, and each of its app automations. A save that fails is logged and leaves
    /// an orphan, as the original does.
    pub(crate) fn remove_automations_for_bot(&self, store: &mut Store, bot_id: &str) {
        let mut host = self.webhook_host(store);
        if let Err(error) = self.webhooks().remove_for_bot(bot_id, &mut host) {
            eprintln!(
                "automations: could not remove deleted bot {bot_id}'s automations yet: {error:?}"
            );
        }
        self.app_triggers().remove_for_bot(bot_id, &mut host);
    }

    /// `tieAutomationsToBots` at start: automations whose bot is already gone are removed, unless no
    /// bot is loaded at all.
    pub(crate) fn tie_automations_to_bots(&self) {
        let mut store = self.store();
        if store.bots.is_empty() {
            return;
        }
        let mut owners: Vec<String> = self
            .webhooks()
            .list()
            .iter()
            .filter_map(|webhook| get_str(webhook, "botId").map(str::to_owned))
            .collect();
        owners.extend(self.app_triggers().bot_ids());
        let mut seen: Vec<String> = Vec::new();
        for bot_id in owners {
            if seen.contains(&bot_id) || store.bot(&bot_id).is_some() {
                continue;
            }
            seen.push(bot_id.clone());
            if self.automations_removal_not_ported(&bot_id).is_none() {
                self.remove_automations_for_bot(&mut store, &bot_id);
            }
        }
    }

    /// The store as the managers' host, for as long as the caller holds it.
    pub(crate) fn webhook_host<'a>(&'a self, store: &'a mut Store) -> StoreHost<'a> {
        StoreHost {
            store,
            data_dir: self.data_dir(),
        }
    }
}
