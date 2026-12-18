//! Per-bot memory & learned-profile routes (`server/routes/bot-memory.ts`, K160):
//! - `GET/PUT /api/bots/{id}/memory`
//! - `POST /api/bots/{id}/memory/reviewed` (Cloud lending review; `404 no route` on personal)
//! - `GET/PUT/DELETE /api/bots/{id}/memory/file`
//! - `GET /api/bots/{id}/memory/mine`, `GET/PUT/DELETE /api/bots/{id}/memory/mine/file`
//! - `GET /api/bots/{id}/memory/journal`
//! - `POST /api/bots/{id}/memory/journal/{changeId}/revert`
//! - `GET /api/profile/learned`, `POST /api/profile/learned/{id}/remove`
//! - `GET /api/bots/{id}/memory/upkeep`, `POST /api/bots/{id}/memory/tidy`
//! - `POST /api/bots/{id}/memory/open`

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::js::{Obj, get_str, now_ms};
use crate::memory_journal::{RevertResult, read_memory_journal};
use crate::memory_store::{
    MEMORY_INDEX, MemoryStoreError, MemoryStoreErrorCode, memory_capacity, memory_overview,
    read_memory_doc,
};
use crate::memory_upkeep::dream::DreamConversation;
use crate::memory_upkeep::files::{ARCHIVE_TOPIC, MemoryFiles};
use crate::memory_upkeep::json::Js;
use crate::memory_upkeep::organize::organize_candidates;
use crate::memory_upkeep::run::{
    Ctx, MIN_ENTRIES_FOR_CONTRADICTIONS, UpkeepBot, UpkeepHost, upkeep_enabled,
};
use crate::memory_upkeep::tidy::contradiction_candidates;
use crate::profile_learned::{LearnedFact, list_learned_facts, remove_learned};
use crate::store::Store;
use crate::turn::App;
use crate::workspace::list_memory_topics;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{
    Answer, BodySlice, Incoming, NO_SUCH_BOT, failed, json_answer, param, read_body, refuse,
};

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/bots/{id}/memory",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("memory")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, params| app.get_bot_memory(params[0])),
    },
    RouteSpec {
        label: "PUT /api/bots/{id}/memory",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bots"), Seg::Id, Seg::Lit("memory")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.put_bot_memory(params[0], req.body_slice())
        }),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/memory/file",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("file"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.get_bot_memory_file(params[0], req.query)
        }),
    },
    RouteSpec {
        label: "PUT /api/bots/{id}/memory/file",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("file"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.put_bot_memory_file(params[0], req.body_slice())
        }),
    },
    RouteSpec {
        label: "DELETE /api/bots/{id}/memory/file",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("file"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.delete_bot_memory_file(params[0], req.query)
        }),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/memory/mine",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("mine"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_app, _req, _params| refuse(404, NO_SUCH_BOT)),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/memory/mine/file",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("mine"),
            Seg::Lit("file"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_app, _req, _params| refuse(404, NO_SUCH_BOT)),
    },
    RouteSpec {
        label: "PUT /api/bots/{id}/memory/mine/file",
        method: Some("PUT"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("mine"),
            Seg::Lit("file"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_app, _req, _params| refuse(404, NO_SUCH_BOT)),
    },
    RouteSpec {
        label: "DELETE /api/bots/{id}/memory/mine/file",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("mine"),
            Seg::Lit("file"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_app, _req, _params| refuse(404, NO_SUCH_BOT)),
    },
    // On a personal server `ownLayer` is absent, so `server/routes/bot-memory.ts:145-148`
    // checks `!layer` before the method check and answers `404 {"error":"no such bot"}`
    // for every HTTP method when `{id}` matches `[\w-]+`.
    RouteSpec {
        label: "ANY /api/bots/{id}/memory/mine/file",
        method: None,
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("mine"),
            Seg::Lit("file"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|_app, _req, _params| refuse(404, NO_SUCH_BOT)),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/memory/journal",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("journal"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.get_bot_memory_journal(params[0], req.query)
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/memory/journal/{changeId}/revert",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("journal"),
            Seg::Id,
            Seg::Lit("revert"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, params| {
            app.revert_bot_memory_journal(params[0], params[1])
        }),
    },
    RouteSpec {
        label: "GET /api/profile/learned",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("profile"), Seg::Lit("learned")]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, _params| app.get_profile_learned()),
    },
    RouteSpec {
        label: "POST /api/profile/learned/{id}/remove",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("profile"),
            Seg::Lit("learned"),
            Seg::Id,
            Seg::Lit("remove"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, params| app.remove_profile_learned(params[0])),
    },
    RouteSpec {
        label: "GET /api/bots/{id}/memory/upkeep",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("upkeep"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, params| app.get_bot_memory_upkeep(params[0])),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/memory/tidy",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("tidy"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, _req, params| app.post_bot_memory_tidy(params[0])),
    },
    RouteSpec {
        label: "POST /api/bots/{id}/memory/open",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("open"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| app.post_bot_memory_open(params[0], req)),
    },
    // `server/routes/bot-memory.ts:125`: personal servers have no `lendingReview`, so the
    // route passes through to the standard `404 {"error":"no route: POST ..."}` response.
    RouteSpec {
        label: "POST /api/bots/{id}/memory/reviewed",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("memory"),
            Seg::Lit("reviewed"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|_app, req, _params| {
            refuse(404, &format!("no route: POST {}", req.path))
        }),
    },
];

fn reply_memory_error(err: MemoryStoreError) -> Answer {
    if err.code == MemoryStoreErrorCode::Conflict {
        let mut map = Obj::new();
        map.insert("error".into(), json!(err.message));
        map.insert("code".into(), json!(err.code.as_str()));
        if let Some(current_hash) = err.current_hash {
            map.insert("currentHash".into(), json!(current_hash));
        }
        if let Some(current) = err.current {
            map.insert("current".into(), json!(current));
        }
        return json_answer(err.status, Value::Object(map));
    }
    json_answer(
        err.status,
        json!({ "error": err.message, "code": err.code.as_str() }),
    )
}

fn journal_entry_for_client(store: &Store, bot_id: &str, mut entry: Obj) -> Value {
    entry.shift_remove("before");
    let thread_title = entry
        .get("threadId")
        .and_then(Value::as_str)
        .and_then(|tid| store.task_by_thread(bot_id, tid))
        .and_then(|task| get_str(task, "title"))
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    if let Some(title) = thread_title {
        entry.insert("threadTitle".into(), json!(title));
    }
    Value::Object(entry)
}

fn upkeep_bot_from(bot: &Obj) -> UpkeepBot {
    UpkeepBot {
        id: get_str(bot, "id").unwrap_or("").to_owned(),
        name: get_str(bot, "name").unwrap_or("").to_owned(),
        memory_upkeep: bot.get("memoryUpkeep").and_then(Value::as_bool),
        memory_enabled: bot.get("memoryEnabled").and_then(Value::as_bool),
    }
}

/// Read-only/local host adapter for `Upkeep::status` and model-free `Upkeep::tidy`.
struct LocalUpkeepHost<'a> {
    app: &'a App,
    bots: Vec<UpkeepBot>,
    has_text_engine_for: HashSet<String>,
    generation: u64,
    paused: bool,
}

impl<'a> LocalUpkeepHost<'a> {
    fn new(app: &'a App, store: &Store) -> Self {
        let (generation, paused) = {
            let rt = app.upkeep_runtime();
            (rt.generation(), rt.paused())
        };
        let mut bots = Vec::with_capacity(store.bots.len());
        let mut has_text_engine_for = HashSet::new();
        for bot in &store.bots {
            let ub = upkeep_bot_from(bot);
            if app.bot_has_text_engine(bot) {
                has_text_engine_for.insert(ub.id.clone());
            }
            bots.push(ub);
        }
        Self {
            app,
            bots,
            has_text_engine_for,
            generation,
            paused,
        }
    }
}

impl UpkeepHost for LocalUpkeepHost<'_> {
    fn bots(&self) -> Vec<UpkeepBot> {
        self.bots.clone()
    }

    fn bot(&self, id: &str) -> Option<UpkeepBot> {
        self.bots.iter().find(|b| b.id == id).cloned()
    }

    fn has_text_engine(&self, bot_id: &str) -> bool {
        self.has_text_engine_for.contains(bot_id)
    }

    fn ask(&mut self, _bot_id: &str, _prompt: &str, _timeout_ms: i64) -> Option<String> {
        // Callers pre-check whether any model step would run and return 501 before invoking tidy.
        None
    }

    fn busy(&self, _bot_id: &str) -> bool {
        false
    }

    fn add_to_about_me(&mut self, _bot_id: &str, _bot_name: &str, _texts: &[String]) -> usize {
        0
    }

    fn source_label(&self, _bot_id: &str, thread_id: &str) -> String {
        thread_id.to_owned()
    }

    fn may_capture(&self, _bot_id: &str, _thread_id: &str) -> bool {
        false
    }

    fn can_dream(&self) -> bool {
        false
    }

    fn conversations(&mut self, _bot_id: &str, _since: f64) -> Vec<DreamConversation> {
        Vec::new()
    }

    fn dreamer(&self) -> Option<String> {
        None
    }

    fn tidy_hour(&self) -> i64 {
        self.app.tidy_hour
    }

    fn now_ms(&self) -> i64 {
        now_ms()
    }

    fn wall_ms(&self) -> i64 {
        now_ms()
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn paused(&self) -> bool {
        self.paused
    }

    fn log(&mut self, _line: &str) {}
}

fn journal_limit(query: &str) -> usize {
    let Some(raw) = param(query, "limit") else {
        return 50;
    };
    let n = openmausbot_runtime::js::to_number(&raw).unwrap_or(f64::NAN);
    // `Math.min(200, Math.max(1, Number(raw) || 50))`
    let base = if n.is_nan() || n == 0.0 { 50.0 } else { n };
    if base.is_infinite() {
        return if base.is_sign_positive() { 200 } else { 1 };
    }
    base.clamp(1.0, 200.0).ceil() as usize
}

impl App {
    fn get_bot_memory(&self, bot_id: &str) -> Answer {
        let store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let overview = match memory_overview(&store.data_dir, bot_id) {
            Ok(ov) => ov,
            Err(err) => return reply_memory_error(err),
        };
        let doc = match read_memory_doc(&store.data_dir, bot_id, MEMORY_INDEX) {
            Ok(doc) => doc,
            Err(err) => return reply_memory_error(err),
        };
        let mut out = overview.to_obj();
        out.insert("text".into(), json!(doc.text));
        out.insert("truncated".into(), Value::Bool(overview.index.truncated));
        json_answer(200, Value::Object(out))
    }

    fn put_bot_memory(&self, bot_id: &str, body: BodySlice<'_>) -> Answer {
        let store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let parsed = match read_body(body) {
            Ok(v) => v,
            Err(answer) => return answer,
        };
        let Some(text) = parsed
            .as_object()
            .and_then(|o| o.get("text"))
            .and_then(Value::as_str)
        else {
            return refuse(400, "text must be a string");
        };
        let mut journal = self.memory_journal();
        match journal.journal_write(
            &store.data_dir,
            bot_id,
            MEMORY_INDEX,
            text,
            "person",
            "api",
            None,
            None,
        ) {
            Ok((doc, _)) => json_answer(
                200,
                json!({
                    "ok": true,
                    "hash": doc.hash,
                    "truncated": memory_capacity(&doc.text).truncated,
                }),
            ),
            Err(err) if err.code == MemoryStoreErrorCode::TooLarge => refuse(400, &err.message),
            Err(err) => reply_memory_error(err),
        }
    }

    fn get_bot_memory_file(&self, bot_id: &str, query: &str) -> Answer {
        let store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let path = param(query, "path").unwrap_or_else(|| MEMORY_INDEX.to_owned());
        match read_memory_doc(&store.data_dir, bot_id, &path) {
            Ok(doc) => json_answer(200, doc.to_value()),
            Err(err) => reply_memory_error(err),
        }
    }

    fn put_bot_memory_file(&self, bot_id: &str, body: BodySlice<'_>) -> Answer {
        let store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let parsed = match read_body(body) {
            Ok(v) => v,
            Err(answer) => return answer,
        };
        let bad = || {
            refuse(
                400,
                "text must be a string; path and expectedHash are optional strings",
            )
        };
        let Some(map) = parsed.as_object() else {
            return bad();
        };
        let Some(text) = map.get("text").and_then(Value::as_str) else {
            return bad();
        };
        let path = match map.get("path") {
            None => MEMORY_INDEX,
            Some(Value::String(s)) => s.as_str(),
            Some(_) => return bad(),
        };
        let expected_hash = match map.get("expectedHash") {
            None => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => return bad(),
        };
        let mut journal = self.memory_journal();
        let (doc, entry) = match journal.journal_write(
            &store.data_dir,
            bot_id,
            path,
            text,
            "person",
            "ui",
            None,
            expected_hash,
        ) {
            Ok(res) => res,
            Err(err) => return reply_memory_error(err),
        };
        let overview = match memory_overview(&store.data_dir, bot_id) {
            Ok(ov) => ov,
            Err(err) => return reply_memory_error(err),
        };
        let mut out = Obj::new();
        out.insert("ok".into(), Value::Bool(true));
        for (k, v) in doc.to_obj() {
            out.insert(k, v);
        }
        out.insert(
            "entry".into(),
            entry.map_or(Value::Null, |e| journal_entry_for_client(&store, bot_id, e)),
        );
        out.insert("overview".into(), overview.to_value());
        json_answer(200, Value::Object(out))
    }

    fn delete_bot_memory_file(&self, bot_id: &str, query: &str) -> Answer {
        let store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let file = param(query, "path").unwrap_or_default();
        let mut journal = self.memory_journal();
        let entry =
            match journal.journal_delete(&store.data_dir, bot_id, &file, "person", "ui", None) {
                Ok(entry) => entry,
                Err(err) => return reply_memory_error(err),
            };
        let overview = match memory_overview(&store.data_dir, bot_id) {
            Ok(ov) => ov,
            Err(err) => return reply_memory_error(err),
        };
        let mut out = Obj::new();
        out.insert("ok".into(), Value::Bool(true));
        out.insert("path".into(), json!(file));
        out.insert(
            "entry".into(),
            entry.map_or(Value::Null, |e| journal_entry_for_client(&store, bot_id, e)),
        );
        out.insert("overview".into(), overview.to_value());
        json_answer(200, Value::Object(out))
    }

    fn get_bot_memory_journal(&self, bot_id: &str, query: &str) -> Answer {
        let store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let limit = journal_limit(query);
        let entries: Vec<Value> = read_memory_journal(&store.data_dir, bot_id, limit)
            .into_iter()
            .map(|e| journal_entry_for_client(&store, bot_id, e))
            .collect();
        json_answer(200, json!({ "entries": entries }))
    }

    fn revert_bot_memory_journal(&self, bot_id: &str, change_id: &str) -> Answer {
        let store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let mut journal = self.memory_journal();
        match journal.revert_change(&store.data_dir, bot_id, change_id, None) {
            RevertResult::Err { status, error } => refuse(status, &error),
            RevertResult::Ok { doc, entry } => {
                let overview = match memory_overview(&store.data_dir, bot_id) {
                    Ok(ov) => ov,
                    Err(err) => return reply_memory_error(err),
                };
                let mut out = Obj::new();
                out.insert("ok".into(), Value::Bool(true));
                for (k, v) in doc.to_obj() {
                    out.insert(k, v);
                }
                out.insert(
                    "entry".into(),
                    entry.map_or(Value::Null, |e| journal_entry_for_client(&store, bot_id, e)),
                );
                out.insert("overview".into(), overview.to_value());
                json_answer(200, Value::Object(out))
            }
        }
    }

    fn get_profile_learned(&self) -> Answer {
        let data_dir = self.store().data_dir.clone();
        let learned: Vec<Value> = list_learned_facts(&data_dir)
            .iter()
            .map(LearnedFact::to_value)
            .collect();
        json_answer(200, json!({ "learned": learned }))
    }

    fn remove_profile_learned(&self, fact_id: &str) -> Answer {
        let data_dir = self.store().data_dir.clone();
        let current_about_me = self.about_me();
        match remove_learned(&data_dir, fact_id, &current_about_me, |next| {
            self.save_about_me(&data_dir, next)
        }) {
            Ok(None) => refuse(404, "That fact was already removed."),
            Ok(Some(_)) => {
                let learned: Vec<Value> = list_learned_facts(&data_dir)
                    .iter()
                    .map(LearnedFact::to_value)
                    .collect();
                json_answer(
                    200,
                    json!({
                        "ok": true,
                        "aboutMe": self.about_me(),
                        "learned": learned,
                    }),
                )
            }
            Err(err) => failed(err),
        }
    }

    fn get_bot_memory_upkeep(&self, bot_id: &str) -> Answer {
        let store = self.store();
        let Some(bot) = store.bot(bot_id) else {
            return refuse(404, NO_SUCH_BOT);
        };
        let enabled = upkeep_enabled(Some(&upkeep_bot_from(bot)));
        let mut host = LocalUpkeepHost::new(self, &store);
        let mut journal = self.memory_journal();
        let mut upkeep = self.memory_upkeep();
        let cx = Ctx {
            files: MemoryFiles {
                data_dir: &store.data_dir,
                db: Some(&store.db),
                tz: &self.time_zone,
            },
            journal: &mut journal,
            host: &mut host,
        };
        let status = upkeep.status(&cx, bot_id).to_value();
        let mut out = Obj::new();
        out.insert("enabled".into(), Value::Bool(enabled));
        if let Value::Object(map) = status {
            for (k, v) in map {
                out.insert(k, v);
            }
        }
        json_answer(200, Value::Object(out))
    }

    fn post_bot_memory_tidy(&self, bot_id: &str) -> Answer {
        let store = self.store();
        let Some(bot) = store.bot(bot_id) else {
            return refuse(404, NO_SUCH_BOT);
        };
        if !upkeep_enabled(Some(&upkeep_bot_from(bot))) {
            return refuse(409, "Switch on Memory upkeep for this bot first.");
        }
        let has_engine = self.bot_has_text_engine(bot);
        let files = MemoryFiles {
            data_dir: &store.data_dir,
            db: Some(&store.db),
            tz: &self.time_zone,
        };
        let today = files.today(now_ms());
        let mut journal = self.memory_journal();
        let mut upkeep = self.memory_upkeep();

        // Fail explicitly with 501 before mutating anything if this bot's notes would trigger
        // a background `generateText` model call (organize or contradiction checks).
        if has_engine {
            let core: HashSet<String> =
                match upkeep.loaded(&store.data_dir).bot_value(bot_id, "core") {
                    Some(Js::Arr(items)) => items
                        .iter()
                        .filter_map(Js::as_str)
                        .map(str::to_owned)
                        .collect(),
                    _ => HashSet::new(),
                };
            let memory_md = files.read_raw(bot_id, MEMORY_INDEX).unwrap_or_default();
            if !organize_candidates(&memory_md, &today, &core).is_empty() {
                return Answer::NotPorted(
                    "POST /api/bots/{id}/memory/tidy organize model call (generateText)".to_owned(),
                );
            }
            if contradiction_candidates(&memory_md, &today).len() >= MIN_ENTRIES_FOR_CONTRADICTIONS
            {
                return Answer::NotPorted(
                    "POST /api/bots/{id}/memory/tidy contradiction model call (generateText)"
                        .to_owned(),
                );
            }
            for topic in list_memory_topics(&store.data_dir, bot_id) {
                if topic.name == ARCHIVE_TOPIC {
                    continue;
                }
                let path = format!("memory/{}", topic.name);
                if let Some(topic_text) = files.read_raw(bot_id, &path)
                    && contradiction_candidates(&topic_text, &today).len() >= 2
                {
                    return Answer::NotPorted(
                        "POST /api/bots/{id}/memory/tidy topic contradiction model call (generateText)"
                            .to_owned(),
                    );
                }
            }
        }

        let mut host = LocalUpkeepHost::new(self, &store);
        let mut cx = Ctx {
            files,
            journal: &mut journal,
            host: &mut host,
        };
        let report = match upkeep.tidy(&mut cx, bot_id) {
            Ok(report) => report,
            Err(err) => return failed(err),
        };
        let overview = match memory_overview(&store.data_dir, bot_id) {
            Ok(ov) => ov,
            Err(err) => return reply_memory_error(err),
        };
        json_answer(
            200,
            json!({
                "report": report.to_js().to_value(),
                "overview": overview.to_value(),
            }),
        )
    }

    fn post_bot_memory_open(&self, bot_id: &str, request: Incoming<'_>) -> Answer {
        let store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        let parsed = match read_body(request.body_slice()) {
            Ok(v) => v,
            Err(answer) => return answer,
        };
        let target = parsed
            .as_object()
            .and_then(|o| o.get("target"))
            .and_then(Value::as_str);
        if !matches!(target, Some("obsidian" | "folder")) {
            return refuse(400, "target must be obsidian or folder");
        }
        let overview = match memory_overview(&store.data_dir, bot_id) {
            Ok(ov) => ov,
            Err(err) => return reply_memory_error(err),
        };
        let workspace_path = overview.workspace_path;
        if request.is_paired_session {
            return json_answer(
                403,
                json!({
                    "error": format!("This only works on the computer running OpenMausBot. The memory folder there is {workspace_path}"),
                    "workspacePath": workspace_path,
                }),
            );
        }
        Answer::NotPorted("POST /api/bots/{id}/memory/open loopback GUI opener".to_owned())
    }
}
