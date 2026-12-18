//! Image settings, avatar preview generation, chat apps, and message reactions routes
//! (`server/routes/image-settings.ts`, `server/routes/chat-apps.ts`, `server/routes/reactions.ts`, F17):
//! - `GET /api/images/openrouter-models` (offline curated list, zero outbound network)
//! - `POST /api/images/test`
//! - `POST /api/bot-defaults/avatar`
//! - `GET /api/threads/{threadId}/messages/{messageId}/app`
//! - `GET /api/threads/{threadId}/messages/{messageId}/app/download`
//! - `POST /api/bots/{botId}/apps/{messageId}/context`
//! - `POST /api/bots/{botId}/apps/{messageId}/rpc`
//! - `POST /api/threads/{threadId}/messages/{messageId}/reactions`
//!
//! `GET/HEAD/OPTIONS /api/page-files/*` is public (pre-gate) and served directly at the front
//! door (`rust/app/src/units/mod.rs`).
//!
//! Not ported (`Answer::NotPorted`, never approximated):
//! - Live OpenRouter image model catalog fetch (serves curated builtin list offline, matching
//!   `GET /api/decider/models`).
//! - Live provider API key probing on `POST /api/images/test` when a provider key is configured.
//! - Live avatar image generation on `POST /api/bot-defaults/avatar` once profile and prompt
//!   validation pass.
//! - Stored chat-app HTML document/download serving, context updates, and MCP RPC calls once a
//!   real app message exists in the conversation.
//! - Applying a reaction mutation / bot-turn trigger on an existing message in
//!   `POST /api/threads/{threadId}/messages/{messageId}/reactions`.

use serde_json::{Value, json};

use crate::js::stringify_raw;
use crate::memory_upkeep::json as js_json;
use crate::profile::parse_profile_patch_opts;
use crate::turn::App;
use crate::visibility::VisibleSet;
use crate::zod;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, NO_SUCH_BOT, is_id, param, read_body, read_body_limited, refuse};

const IMAGES_TEST_BODY_LIMIT: usize = 8_192;
const APP_CONTEXT_BODY_LIMIT: usize = 64_000;
const APP_RPC_BODY_LIMIT: usize = 128 * 1024 + 16_384;
const AVATAR_DIRECTION_MAX_CHARS: usize = 400;

const IMAGE_PROVIDERS: &[&str] = &[
    "openai",
    "xai",
    "gemini",
    "openrouter",
    "higgsfield",
    "custom",
];

const OPENROUTER_IMAGE_MODELS: &[(&str, &str)] = &[
    (
        "google/gemini-2.5-flash-image",
        "Google: Nano Banana (Gemini 2.5 Flash Image)",
    ),
    (
        "google/gemini-3.1-flash-image",
        "Google: Nano Banana 2 (Gemini 3.1 Flash Image)",
    ),
    (
        "google/gemini-3-pro-image",
        "Google: Nano Banana Pro (Gemini 3 Pro Image)",
    ),
    ("openai/gpt-image-2", "OpenAI: GPT Image 2"),
    (
        "black-forest-labs/flux-3-image",
        "Black Forest Labs: FLUX 3 Image",
    ),
    (
        "bytedance-seed/seedream-5-0-pro",
        "ByteDance Seed: Seedream 5.0 Pro",
    ),
    ("x-ai/grok-imagine-image-2.0", "xAI: Grok Imagine Image 2.0"),
    ("qwen/qwen-image-3", "Qwen: Qwen Image 3"),
];

const REACTIONS: &[&str] = &["👍", "👎", "❤️", "😂", "🎉", "👀"];
const APP_RPC_METHODS: &[&str] = &[
    "tools/call",
    "resources/read",
    "ui/open-link",
    "ui/message",
    "ui/update-model-context",
];

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "GET /api/images/openrouter-models",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("images"), Seg::Lit("openrouter-models")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, _| app.get_images_openrouter_models()),
    },
    RouteSpec {
        label: "POST /api/images/test",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("images"), Seg::Lit("test")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_images_test(&req)),
    },
    RouteSpec {
        label: "POST /api/bot-defaults/avatar",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("bot-defaults"), Seg::Lit("avatar")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_bot_defaults_avatar(&req)),
    },
    RouteSpec {
        label: "GET /api/threads/{threadId}/messages/{messageId}/app",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("threads"),
            Seg::Id,
            Seg::Lit("messages"),
            Seg::Id,
            Seg::Lit("app"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.get_thread_message_app(&req, params[0], params[1], false)
        }),
    },
    RouteSpec {
        label: "GET /api/threads/{threadId}/messages/{messageId}/app/download",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("threads"),
            Seg::Id,
            Seg::Lit("messages"),
            Seg::Id,
            Seg::Lit("app"),
            Seg::Lit("download"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.get_thread_message_app(&req, params[0], params[1], true)
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{botId}/apps/{messageId}/context",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("apps"),
            Seg::Id,
            Seg::Lit("context"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.post_bot_app_action(&req, params[0], params[1], "context")
        }),
    },
    RouteSpec {
        label: "POST /api/bots/{botId}/apps/{messageId}/rpc",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("apps"),
            Seg::Id,
            Seg::Lit("rpc"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.post_bot_app_action(&req, params[0], params[1], "rpc")
        }),
    },
    RouteSpec {
        label: "POST /api/threads/{threadId}/messages/{messageId}/reactions",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("threads"),
            Seg::Id,
            Seg::Lit("messages"),
            Seg::Id,
            Seg::Lit("reactions"),
        ]),
        paired_allowed: true,
        handler: RouteHandler::Sync(|app, req, params| {
            app.post_thread_message_reaction(&req, params[0], params[1])
        }),
    },
];

fn no_store(status: u16, body: &Value) -> Answer {
    Answer::Bytes {
        status,
        headers: vec![
            ("cache-control".into(), "no-store".into()),
            ("content-type".into(), "application/json".into()),
        ],
        body: stringify_raw(body).into_bytes(),
    }
}

fn strip_reaction_variants(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            let cp = c as u32;
            cp != 0xFE0F && !(0x1F3FB..=0x1F3FF).contains(&cp)
        })
        .collect()
}

fn parse_slack_name(lower: &str) -> Option<&str> {
    let trimmed = lower.strip_prefix(':').unwrap_or(lower);
    let trimmed = trimmed.strip_suffix(':').unwrap_or(trimmed);
    let base = if let Some((name, tone)) = trimmed.split_once("::skin-tone-") {
        if tone.len() == 1 && matches!(tone.as_bytes()[0], b'2'..=b'6') {
            name
        } else {
            return None;
        }
    } else {
        trimmed
    };
    if !base.is_empty()
        && base.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'+' | b'-')
        })
    {
        Some(base)
    } else {
        None
    }
}

fn normalize_reaction(raw: Option<&Value>) -> Option<&'static str> {
    let s = raw?.as_str()?;
    if s.chars().count() > 64 {
        return None;
    }
    let value = s.trim();
    let lower = value.to_ascii_lowercase();
    if let Some(name) = parse_slack_name(&lower) {
        return match name {
            "+1" | "thumbsup" => Some("👍"),
            "-1" | "thumbsdown" => Some("👎"),
            "heart" => Some("❤️"),
            "joy" => Some("😂"),
            "tada" => Some("🎉"),
            "eyes" => Some("👀"),
            _ => None,
        };
    }
    let bare = strip_reaction_variants(value);
    REACTIONS
        .iter()
        .copied()
        .find(|&r| strip_reaction_variants(r) == bare)
}

fn image_provider_key(cfg: &Value, provider: &str) -> Option<String> {
    let ptr = match provider {
        "openai" => "/imageGen/key",
        "xai" => "/xai/key",
        "gemini" => "/imageGen/geminiKey",
        "openrouter" => "/openrouter/key",
        "custom" => "/imageGen/customApiKey",
        _ => return None,
    };
    cfg.pointer(ptr)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl App {
    fn get_images_openrouter_models(&self) -> Answer {
        let models: Vec<Value> = OPENROUTER_IMAGE_MODELS
            .iter()
            .map(|(id, name)| json!({ "id": id, "name": name }))
            .collect();
        no_store(200, &json!({ "source": "builtin", "models": models }))
    }

    fn post_images_test(&self, req: &Incoming<'_>) -> Answer {
        let body = match read_body_limited(req.body_slice(), IMAGES_TEST_BODY_LIMIT) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        let Some(provider) = body
            .get("provider")
            .and_then(Value::as_str)
            .filter(|p| IMAGE_PROVIDERS.contains(p))
        else {
            return refuse(
                400,
                &format!("provider must be one of {}", IMAGE_PROVIDERS.join(", ")),
            );
        };
        if provider == "higgsfield" {
            return no_store(200, &json!({ "ok": false, "reason": "not_connected" }));
        }
        let cfg = self.live_config_json();
        if provider == "custom" {
            let has_url = cfg
                .pointer("/imageGen/customUrl")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_url {
                return no_store(200, &json!({ "ok": false, "reason": "no_url" }));
            }
        }
        if image_provider_key(&cfg, provider).is_none() {
            return no_store(200, &json!({ "ok": false, "reason": "no_key" }));
        }
        Answer::NotPorted(format!(
            "live image provider key probe for {provider} (F17)"
        ))
    }

    fn post_bot_defaults_avatar(&self, req: &Incoming<'_>) -> Answer {
        let body = match read_body(req.body_slice()) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        let Some(obj) = body.as_object() else {
            return refuse(400, "avatar preview must be a JSON object");
        };
        match obj.get("profile") {
            Some(Value::Object(profile_obj)) => {
                if let Err(msg) = parse_profile_patch_opts(profile_obj, true) {
                    return refuse(400, &msg);
                }
            }
            other => {
                let raw_js = js_json::parse(&String::from_utf8_lossy(req.body));
                let prof_js = raw_js.as_ref().and_then(|v| v.get("profile"));
                let msg = if other.is_none() {
                    zod::invalid_type("object", None)
                } else {
                    zod::invalid_type("object", prof_js)
                };
                return refuse(400, &msg);
            }
        }
        if let Some(prompt_val) = obj.get("prompt") {
            match prompt_val.as_str() {
                Some(s) if zod::code_points(s.trim()) <= AVATAR_DIRECTION_MAX_CHARS => {}
                Some(_) => {
                    return refuse(
                        400,
                        &zod::too_big("string", AVATAR_DIRECTION_MAX_CHARS as f64, true),
                    );
                }
                None => {
                    let raw_js = js_json::parse(&String::from_utf8_lossy(req.body));
                    let p_js = raw_js.as_ref().and_then(|v| v.get("prompt"));
                    return refuse(400, &zod::invalid_type("string", p_js));
                }
            }
        }
        Answer::NotPorted("live avatar image generation (F17)".into())
    }

    fn get_thread_message_app(
        &self,
        req: &Incoming<'_>,
        thread_id: &str,
        message_id: &str,
        download: bool,
    ) -> Answer {
        let mut store = self.store();
        if store.bot_by_thread(thread_id).is_none() {
            return refuse(404, "no such conversation");
        }
        let visible = VisibleSet::new(&store.bots, req.viewer.clone());
        if !visible.everything() && !visible.thread(thread_id, &store.bots) {
            return refuse(404, "no such conversation");
        }
        let has_app = store
            .messages_for(thread_id)
            .map(|msgs| {
                msgs.iter().any(|m| {
                    m.get("id").and_then(Value::as_str) == Some(message_id)
                        && m.get("kind").and_then(Value::as_str) == Some("app")
                        && m.get("app").is_some_and(Value::is_object)
                })
            })
            .unwrap_or(false);
        if !has_app {
            return refuse(404, "no app on that message");
        }
        if let Some(asked) = param(req.query, "rev")
            && (asked.is_empty() || asked.len() > 6 || !asked.bytes().all(|b| b.is_ascii_digit()))
        {
            return refuse(400, "rev must be a version number");
        }
        if download {
            Answer::NotPorted("chat app HTML download (F17)".into())
        } else {
            Answer::NotPorted("chat app document serving (F17)".into())
        }
    }

    fn post_bot_app_action(
        &self,
        req: &Incoming<'_>,
        bot_id: &str,
        message_id: &str,
        action: &str,
    ) -> Answer {
        let limit = if action == "rpc" {
            APP_RPC_BODY_LIMIT
        } else {
            APP_CONTEXT_BODY_LIMIT
        };
        let body = match read_body_limited(req.body_slice(), limit) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        let Some(obj) = body.as_object() else {
            return refuse(400, "threadId is required");
        };
        let Some(thread_id) = obj
            .get("threadId")
            .and_then(Value::as_str)
            .filter(|s| is_id(s))
        else {
            return refuse(400, "threadId is required");
        };
        let mut store = self.store();
        if store.bot(bot_id).is_none() {
            return refuse(404, NO_SUCH_BOT);
        }
        if store.task_by_thread(bot_id, thread_id).is_none() {
            return refuse(404, "no such conversation");
        }
        let app_source = store
            .messages_for(thread_id)
            .ok()
            .and_then(|msgs| {
                msgs.iter().find(|m| {
                    m.get("id").and_then(Value::as_str) == Some(message_id)
                        && m.get("kind").and_then(Value::as_str) == Some("app")
                        && m.get("app").is_some_and(Value::is_object)
                        && m.get("from")
                            .and_then(|f| f.get("botId"))
                            .and_then(Value::as_str)
                            .is_none_or(|b| b == bot_id)
                })
            })
            .and_then(|m| {
                m.get("app")
                    .and_then(|a| a.get("source"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let Some(source) = app_source else {
            return refuse(404, "That app is not in this conversation.");
        };
        if action == "context" {
            return Answer::NotPorted("chat app context update (F17)".into());
        }
        if source != "mcp" {
            return refuse(404, "That app has no server to call.");
        }
        let method = obj.get("method").and_then(Value::as_str);
        if method.is_none_or(|m| !APP_RPC_METHODS.contains(&m)) {
            return refuse(
                400,
                &format!("method must be one of {}", APP_RPC_METHODS.join(", ")),
            );
        }
        if let Some(params) = obj.get("params")
            && !params.is_object()
        {
            return refuse(400, "params must be an object");
        }
        Answer::NotPorted("chat app MCP RPC dispatch (F17)".into())
    }

    fn post_thread_message_reaction(
        &self,
        req: &Incoming<'_>,
        thread_id: &str,
        message_id: &str,
    ) -> Answer {
        let body = match read_body(req.body_slice()) {
            Ok(v) => v,
            Err(ans) => return ans,
        };
        if normalize_reaction(body.get("emoji")).is_none() {
            return refuse(
                400,
                &format!("emoji must be one of {}", REACTIONS.join(" ")),
            );
        }
        if let Some(on_val) = body.get("on")
            && !on_val.is_boolean()
        {
            return refuse(400, "on must be true or false");
        }
        let found = self
            .store()
            .messages_for(thread_id)
            .map(|msgs| {
                msgs.iter()
                    .any(|m| m.get("id").and_then(Value::as_str) == Some(message_id))
            })
            .unwrap_or(false);
        if !found {
            return refuse(404, "no such message");
        }
        Answer::NotPorted("persisting message reactions and reply triggers (F17)".into())
    }
}
