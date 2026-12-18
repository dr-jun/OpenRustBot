//! What is done about a run that failed (`server/host/chief-notices.ts`): OpenMausBot starts the
//! thread once more by itself, and when that fails too, or may not be tried, the bot's Chief of
//! Staff is told in its "Problems to look at" thread and started about it. Where no Chief answers
//! for the bot, the person is told.
//!
//! Not ported, so every failure is treated as one nothing names: the failures the original knows by
//! their words, stop reason or flags (a usage limit, a sign-out, credits, a refusal, a cap, a stall,
//! no room for another program, a run stopped for memory) and what it does about each instead of a
//! retry; a report that waits because its Chief is busy (the person is told instead); rooms, Team
//! Cloud routing, confined and read-and-draft conversations, hand-offs (`assignerOf`).

use std::sync::Arc;

use serde_json::{Value, json};

use crate::incidents::{
    AUTO_RETRY_LEAD, Folded, INCIDENTS_THREAD_TITLE, Incident, IncidentCount,
    OLD_INCIDENTS_THREAD_TITLE, RETRY_LEAD, Retry, auto_retry_text, chief_for_bot, folded_line,
    incident_chip, incident_context, incident_text,
};
use crate::js::{Obj, get, get_i64, get_str, now_ms, obj, truthy};
use crate::redact::redact_secrets_in_text;
use crate::store::{Res, Store};
use crate::turn::{App, DirectSend, failed_turn_tool, notify, start_turn};

/// The chats a Chief's line for the problems it was not started for names (`FOLDED_LISTED`).
const FOLDED_LISTED: usize = 5;

fn last_user_text(store: &mut Store, thread_id: &str) -> Res<String> {
    Ok(store
        .active_path(thread_id)?
        .iter()
        .rev()
        .find(|line| get_str(line, "role") == Some("user"))
        .and_then(|line| get_str(line, "text"))
        .unwrap_or("")
        .to_owned())
}

/// `reportIncident` for a direct turn that failed: `detail` is why.
pub(crate) fn report_incident(
    app: &Arc<App>,
    store: &mut Store,
    bot_id: &str,
    thread_id: &str,
    detail: &str,
) -> Res<()> {
    let Some(bot) = store.bot(bot_id).cloned() else {
        return Ok(());
    };
    let title = store
        .task_by_thread(bot_id, thread_id)
        .and_then(|task| get_str(task, "title"))
        .map(str::to_owned);
    let (last_request, last_reply) = incident_context(store.messages_for(thread_id)?);
    let incident = Incident {
        bot_id: bot_id.to_owned(),
        bot_name: get_str(&bot, "name").unwrap_or("").to_owned(),
        thread_id: thread_id.to_owned(),
        title,
        detail: redact_secrets_in_text(detail),
        last_request,
        last_reply,
    };
    let count = app.incidents().note(thread_id, now_ms());
    if count.muted {
        return Ok(());
    }
    let Some(chief) = chief_for_bot(&store.bots, &bot).cloned() else {
        return report(app, store, &incident, count, None, None);
    };
    let answered = last_user_text(store, thread_id)?;
    if answered.starts_with(AUTO_RETRY_LEAD) {
        return report(
            app,
            store,
            &incident,
            count,
            Some(&chief),
            Some(Retry::Retried),
        );
    }
    if answered.starts_with(RETRY_LEAD) || !count.may_retry {
        return report(app, store, &incident, count, Some(&chief), None);
    }
    // One more start, once the failed turn's own handling is done.
    let failed_at = now_ms();
    let app = Arc::clone(app);
    tokio::spawn(async move {
        let mut store = app.store();
        if let Err(error) = retry_or_report(&app, &mut store, &incident, count, &chief, failed_at) {
            eprintln!("[incident] {}: {error}", incident.thread_id);
        }
    });
    Ok(())
}

fn retry_or_report(
    app: &Arc<App>,
    store: &mut Store,
    incident: &Incident,
    count: IncidentCount,
    chief: &Obj,
    failed_at: i64,
) -> Res<()> {
    let (bot_id, thread_id) = (incident.bot_id.as_str(), incident.thread_id.as_str());
    if store.bot(bot_id).is_none() || store.task_by_thread(bot_id, thread_id).is_none() {
        return Ok(());
    }
    let written_since = store.active_path(thread_id)?.iter().any(|line| {
        get_str(line, "role") == Some("user") && get_i64(line, "at").unwrap_or(0) > failed_at
    });
    let not_retried = if written_since {
        "someone wrote in that thread since".to_owned()
    } else {
        match retry_thread(app, store, chief, bot_id, thread_id) {
            Ok(()) => return Ok(()),
            Err(why) => format!("its retry could not start ({why})"),
        }
    };
    report(
        app,
        store,
        incident,
        count,
        Some(chief),
        Some(Retry::NotRetried(not_retried)),
    )
}

/// `retryThread`, the automatic one: the thread is started again with a note saying who asked.
/// `Err`: why it cannot run again now (`retryRefusal`), or why the start failed.
fn retry_thread(
    app: &Arc<App>,
    store: &mut Store,
    chief: &Obj,
    bot_id: &str,
    thread_id: &str,
) -> Result<(), String> {
    if store.thread_busy(bot_id, thread_id) {
        return Err(
            "that thread is still running — wait for it to settle before retrying".to_owned(),
        );
    }
    // A thread that finished a run since it was last reported has nothing to resume.
    if let Some(reported_at) = app.incidents().last_at(thread_id) {
        let finished = store.active_path(thread_id)?.iter().any(|line| {
            get(line, "turnSucceeded") == Some(&Value::Bool(true))
                && get_i64(line, "at").unwrap_or(0) > reported_at
        });
        if finished {
            return Err("that thread has finished a run since it was reported — there is nothing to retry; read what it did before deciding anything else".to_owned());
        }
    }
    let chief_name = get_str(chief, "name").unwrap_or("");
    let send = DirectSend {
        bot_id: bot_id.to_owned(),
        thread_id: thread_id.to_owned(),
        text: auto_retry_text(chief_name),
        send_id: None,
        reply_to_id: None,
        peer_ask: Some(
            json!({ "botId": get_str(chief, "id").unwrap_or(""), "name": chief_name, "unattended": true }),
        ),
        sender: None,
        unattended: true,
        follow_up: None,
        is_person: false,
    };
    start_turn(app, store, &send)
        .map(|_| ())
        .map_err(|error| error.message)
}

/// `report` and `deliver`: the Chief hears, in its notices thread, and is started about it; the
/// person hears where no Chief does.
fn report(
    app: &Arc<App>,
    store: &mut Store,
    incident: &Incident,
    count: IncidentCount,
    chief: Option<&Obj>,
    retry: Option<Retry>,
) -> Res<()> {
    let Some(bot) = store.bot(&incident.bot_id).cloned() else {
        return Ok(());
    };
    let (chip, thread_id) = (incident_chip(incident), incident.thread_id.as_str());
    let Some(chief) = chief else {
        notify(store, "incident", &bot, thread_id, &chip);
        return Ok(());
    };
    let (chief_id, chief_name) = (
        get_str(chief, "id").unwrap_or("").to_owned(),
        get_str(chief, "name").unwrap_or("").to_owned(),
    );
    // The Chief's thread for such reports: the one it has, else one it opens itself.
    let kept = store
        .bot(&chief_id)
        .and_then(|chief| get(chief, "tasks"))
        .and_then(Value::as_array)
        .and_then(|tasks| {
            tasks.iter().filter_map(Value::as_object).find(|task| {
                matches!(
                    get_str(task, "title"),
                    Some(INCIDENTS_THREAD_TITLE | OLD_INCIDENTS_THREAD_TITLE)
                ) && !truthy(get(task, "archivedAt"))
            })
        })
        .and_then(|task| get_str(task, "threadId"))
        .map(str::to_owned);
    let notices = match kept {
        Some(thread) => Some(thread),
        None => {
            let opened_by = json!({ "botId": chief_id, "name": chief_name, "at": now_ms() });
            store
                .create_task(
                    &chief_id,
                    Some(INCIDENTS_THREAD_TITLE),
                    false,
                    Some(&opened_by),
                )?
                .and_then(|task| get_str(&task, "threadId").map(str::to_owned))
        }
    };
    let Some(notices) = notices.filter(|notices| notices != thread_id) else {
        notify(store, "incident", &bot, thread_id, &chip);
        return Ok(());
    };
    let title = store
        .task_by_thread(&incident.bot_id, thread_id)
        .and_then(|task| get_str(task, "title"))
        .map_or_else(
            || format!("{}'s conversation", incident.bot_name),
            str::to_owned,
        );
    let thread_ref = json!({ "botId": incident.bot_id, "threadId": thread_id, "title": title });
    let spent = app.incidents().take_chief_turn(&chief_id, now_ms());
    if let Some(until) = spent {
        // Past its hour's share the Chief is not started again: one line counts the problems.
        fold(
            app,
            store,
            &chief_id,
            &chief_name,
            &notices,
            until,
            incident,
            &title,
            thread_ref,
        )?;
        notify(store, "incident", &bot, thread_id, &chip);
        return Ok(());
    }
    store.append_message(
        &notices,
        obj(json!({ "role": "bot", "kind": "activity", "tool": { "name": chip, "ok": false }, "threadRef": thread_ref })),
    )?;
    if store.thread_busy(&chief_id, &notices) {
        // The original keeps the report for when the Chief is free (the steer queue: not ported).
        eprintln!(
            "[incident] {thread_id}: not ported: a report that waits for a busy Chief; the person is told instead"
        );
        notify(store, "incident", &bot, thread_id, &chip);
        return Ok(());
    }
    let send = DirectSend {
        bot_id: chief_id,
        thread_id: notices.clone(),
        text: incident_text(incident, count, retry.as_ref()),
        send_id: None,
        reply_to_id: None,
        peer_ask: Some(
            json!({ "botId": incident.bot_id, "name": incident.bot_name, "unattended": true, "incident": { "threadId": thread_id } }),
        ),
        sender: None,
        unattended: true,
        follow_up: None,
        is_person: false,
    };
    if let Err(error) = start_turn(app, store, &send) {
        // incidentRefused: the report could not reach the Chief, so the person hears of it.
        let refused = format!(
            "the problem report could not reach {chief_name} — {}",
            error.message
        );
        store.append_message(
            &notices,
            obj(json!({ "role": "bot", "kind": "activity", "tool": failed_turn_tool(&refused) })),
        )?;
        notify(store, "incident", &bot, thread_id, &chip);
    }
    Ok(())
}

/// `fold`: the Chief's notices thread keeps one line for the problems of this hour it was not
/// started for, naming the chats they came from and linking the newest.
#[allow(clippy::too_many_arguments)]
fn fold(
    app: &Arc<App>,
    store: &mut Store,
    chief_id: &str,
    chief_name: &str,
    notices: &str,
    until: i64,
    incident: &Incident,
    title: &str,
    thread_ref: Value,
) -> Res<()> {
    let now = now_ms();
    let (count, chats, until, open_line) = {
        let incidents = app.incidents();
        let same = incidents
            .folded
            .get(chief_id)
            .filter(|open| open.thread_id == notices && open.until > now);
        let mut chats = same.map(|open| open.chats.clone()).unwrap_or_default();
        if !chats
            .iter()
            .any(|(thread, _)| thread == &incident.thread_id)
        {
            chats.push((
                incident.thread_id.clone(),
                format!("{} · {title}", incident.bot_name),
            ));
        }
        (
            same.map_or(0, |open| open.count) + 1,
            chats,
            until.max(same.map_or(0, |open| open.until)),
            same.map(|open| open.message_id.clone()),
        )
    };
    let list = chats
        .iter()
        .take(FOLDED_LISTED)
        .map(|(_, name)| name.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    let tool = json!({ "name": folded_line(count, chief_name, &list), "ok": false });
    let patched = match &open_line {
        Some(id) => store.patch_message(
            notices,
            id,
            obj(json!({ "tool": tool, "threadRef": thread_ref })),
        )?,
        None => None,
    };
    let line = match patched {
        Some(line) => line,
        None => store.append_message(
            notices,
            obj(
                json!({ "role": "bot", "kind": "activity", "tool": tool, "threadRef": thread_ref }),
            ),
        )?,
    };
    app.incidents().folded.insert(
        chief_id.to_owned(),
        Folded {
            thread_id: notices.to_owned(),
            message_id: get_str(&line, "id").unwrap_or("").to_owned(),
            count,
            until,
            chats,
        },
    );
    Ok(())
}
