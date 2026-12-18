//! Engine instances, CLI probing, decider settings, and thread model sync (feature F15):
//! - `GET /api/instances`, `GET /api/instances/hidden`, `GET /api/instances/ollama`
//! - `GET /api/health/engines`
//! - `GET /api/cli-candidates`, `POST /api/cli-test`
//! - `GET /api/decider/models`, `POST /api/decider/test`
//! - `POST /api/bots/{id}/threads/follow-model`
//! - `POST /api/instances/(antigravity-accounts|chatgpt-accounts|claude-accounts|claude-bedrock|claude-endpoint|codex-endpoint|openai-compat)`
//! - `PATCH/DELETE /api/instances/{name}`
//! - `PATCH /api/instances/{name}/(icon|claude-endpoint|codex-endpoint|claude-bedrock)`
//! - `POST /api/instances/{name}/(claude-update|refresh-models|install|check|auth/start|auth/complete|auth/cancel|auth/sign-out)`
//! - `GET /api/instances/{name}/auth/status`
//! - `GET /api/instances/{name}/leftover-files`, `POST /api/instances/{name}/leftover-files/remove`
//!
//! Not ported (`501`, before mutating state):
//! - Describing non-fixture/live provider fleets (`GET /api/instances`, `GET /api/health/engines`
//!   when no fixture `claude` CLI is active or extra live provider instances are configured).
//! - Probing arbitrary local CLI executables (`POST /api/cli-test` with a non-empty path).
//! - Querying a live Ollama server, testing a live external decider key, running provider OAuth /
//!   runtime installs / Claude CLI updates / Antigravity temp scans, or persisting added provider
//!   accounts/endpoints.

use std::collections::HashSet;
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::js::{Obj, get, get_str, trim, truthy, undefined, utf16_len};
use crate::turn::App;

use super::mcp_servers::no_store;
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer, param, read_body, read_body_limited};

const SEALED_CATALOG_JSON: &str = include_str!("instances_catalog.json");
const MAX_THREAD_IDS: usize = 10_000;
const MAX_DECIDER_KEY_LEN: usize = 512;
const OPENROUTER_MODEL_ID_MAX: usize = 120;

const OPENROUTER_DECIDER_MODELS: &[(&str, &str)] = &[
    ("typesafe/jev-1.13", "TypeSafe: Jev 1.13"),
    (
        "perplexity/pplx-decider-v1.1-27b",
        "Perplexity: Decider V1.1 27B",
    ),
    (
        "openai/gpt-6-luna-decisions",
        "OpenAI: GPT-6 Luna Decisions",
    ),
    ("nace-ai/drex-v1.5", "Nace.AI: Drex v1.5"),
    (
        "microsoft/microsoft-decision-1",
        "Microsoft: Microsoft-Decision-1",
    ),
    ("cloudflare/clef-flash", "Cloudflare: Clef Flash"),
    ("inception/mercury-decide", "Inception: Mercury Decide"),
    ("cloudflare/clef", "Cloudflare: Clef"),
    ("nace-ai/drex-v2.0", "Nace.AI: Drex v2.0"),
    ("google/gemini-decision-1", "Google: Gemini Decision 1"),
];

pub(super) const ROUTES: &[RouteSpec] = &[
    RouteSpec {
        label: "POST /api/bots/{id}/threads/follow-model",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("bots"),
            Seg::Id,
            Seg::Lit("threads"),
            Seg::Lit("follow-model"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.post_bot_threads_follow_model(&req, p[0])),
    },
    RouteSpec {
        label: "GET /api/cli-candidates",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("cli-candidates")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.get_cli_candidates(&req)),
    },
    RouteSpec {
        label: "POST /api/cli-test",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("cli-test")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_cli_test(&req)),
    },
    RouteSpec {
        label: "GET /api/decider/models",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("decider"), Seg::Lit("models")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, _| app.get_decider_models()),
    },
    RouteSpec {
        label: "POST /api/decider/test",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("decider"), Seg::Lit("test")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_decider_test(&req)),
    },
    RouteSpec {
        label: "GET /api/health/engines",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("health"), Seg::Lit("engines")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, _| app.get_health_engines()),
    },
    RouteSpec {
        label: "GET /api/instances",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, _| app.get_instances()),
    },
    RouteSpec {
        label: "GET /api/instances/hidden",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::Lit("hidden")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, _| app.get_instances_hidden()),
    },
    RouteSpec {
        label: "GET /api/instances/ollama",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::Lit("ollama")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.get_instances_ollama(&req)),
    },
    RouteSpec {
        label: "POST /api/instances/antigravity-accounts",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::Lit("antigravity-accounts")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_antigravity_accounts(&req)),
    },
    RouteSpec {
        label: "POST /api/instances/chatgpt-accounts",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::Lit("chatgpt-accounts")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_chatgpt_accounts(&req)),
    },
    RouteSpec {
        label: "POST /api/instances/claude-accounts",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::Lit("claude-accounts")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_claude_accounts(&req)),
    },
    RouteSpec {
        label: "POST /api/instances/claude-bedrock",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::Lit("claude-bedrock")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_claude_bedrock(&req)),
    },
    RouteSpec {
        label: "POST /api/instances/claude-endpoint",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::Lit("claude-endpoint")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_agent_endpoint(&req, false)),
    },
    RouteSpec {
        label: "POST /api/instances/codex-endpoint",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::Lit("codex-endpoint")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_agent_endpoint(&req, true)),
    },
    RouteSpec {
        label: "POST /api/instances/openai-compat",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::Lit("openai-compat")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, _| app.post_openai_compat(&req)),
    },
    RouteSpec {
        label: "PATCH /api/instances/{name}",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::FileName]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.patch_instance(&req, p[0])),
    },
    RouteSpec {
        label: "DELETE /api/instances/{name}",
        method: Some("DELETE"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::FileName]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, p| app.delete_instance(p[0])),
    },
    RouteSpec {
        label: "PATCH /api/instances/{name}/icon",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::FileName, Seg::Lit("icon")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.patch_instance_icon(&req, p[0])),
    },
    RouteSpec {
        label: "PATCH /api/instances/{name}/claude-endpoint",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("instances"),
            Seg::FileName,
            Seg::Lit("claude-endpoint"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.patch_agent_endpoint(&req, p[0], false)),
    },
    RouteSpec {
        label: "PATCH /api/instances/{name}/codex-endpoint",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("instances"),
            Seg::FileName,
            Seg::Lit("codex-endpoint"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.patch_agent_endpoint(&req, p[0], true)),
    },
    RouteSpec {
        label: "PATCH /api/instances/{name}/claude-bedrock",
        method: Some("PATCH"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("instances"),
            Seg::FileName,
            Seg::Lit("claude-bedrock"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.patch_claude_bedrock(&req, p[0])),
    },
    RouteSpec {
        label: "POST /api/instances/{name}/claude-update",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("instances"),
            Seg::FileName,
            Seg::Lit("claude-update"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.post_instance_claude_update(&req, p[0])),
    },
    RouteSpec {
        label: "GET /api/instances/{name}/auth/status",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("instances"),
            Seg::FileName,
            Seg::Lit("auth"),
            Seg::Lit("status"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, p| app.get_instance_auth_status(p[0])),
    },
    RouteSpec {
        label: "POST /api/instances/{name}/refresh-models",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("instances"),
            Seg::FileName,
            Seg::Lit("refresh-models"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_instance_action(&req, p[0], "refresh-models")
        }),
    },
    RouteSpec {
        label: "POST /api/instances/{name}/install",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::FileName, Seg::Lit("install")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.post_instance_action(&req, p[0], "install")),
    },
    RouteSpec {
        label: "POST /api/instances/{name}/check",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[Seg::Lit("instances"), Seg::FileName, Seg::Lit("check")]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| app.post_instance_action(&req, p[0], "check")),
    },
    RouteSpec {
        label: "POST /api/instances/{name}/auth/start",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("instances"),
            Seg::FileName,
            Seg::Lit("auth"),
            Seg::Lit("start"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_instance_action(&req, p[0], "auth/start")
        }),
    },
    RouteSpec {
        label: "POST /api/instances/{name}/auth/complete",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("instances"),
            Seg::FileName,
            Seg::Lit("auth"),
            Seg::Lit("complete"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_instance_action(&req, p[0], "auth/complete")
        }),
    },
    RouteSpec {
        label: "POST /api/instances/{name}/auth/cancel",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("instances"),
            Seg::FileName,
            Seg::Lit("auth"),
            Seg::Lit("cancel"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_instance_action(&req, p[0], "auth/cancel")
        }),
    },
    RouteSpec {
        label: "POST /api/instances/{name}/auth/sign-out",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("instances"),
            Seg::FileName,
            Seg::Lit("auth"),
            Seg::Lit("sign-out"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_instance_action(&req, p[0], "auth/sign-out")
        }),
    },
    RouteSpec {
        label: "GET /api/instances/{name}/leftover-files",
        method: Some("GET"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("instances"),
            Seg::FileName,
            Seg::Lit("leftover-files"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, _req, p| app.get_instance_leftover_files(p[0])),
    },
    RouteSpec {
        label: "POST /api/instances/{name}/leftover-files/remove",
        method: Some("POST"),
        pattern: RoutePattern::Exact(&[
            Seg::Lit("instances"),
            Seg::FileName,
            Seg::Lit("leftover-files"),
            Seg::Lit("remove"),
        ]),
        paired_allowed: false,
        handler: RouteHandler::Sync(|app, req, p| {
            app.post_instance_leftover_files_remove(&req, p[0])
        }),
    },
];

fn err_json(status: u16, msg: &str) -> Answer {
    json_answer(status, json!({ "error": msg }))
}

fn require_json_ct(req: &Incoming<'_>) -> Result<(), Answer> {
    let ct = req
        .content_type
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    if !ct.starts_with("application/json") {
        return Err(err_json(415, "content-type must be application/json"));
    }
    Ok(())
}

fn check_company_readonly(instance_id: &str) -> Result<(), Answer> {
    if instance_id.starts_with("company.") {
        return Err(err_json(
            403,
            "Company accounts are read-only here. Manage this connection in desktop Settings.",
        ));
    }
    Ok(())
}

fn shell_single_quote(s: &str) -> String {
    s.replace('\'', "'\\''")
}

fn replace_cli_placeholder(value: &mut Value, cli: &str, quoted: &str) {
    match value {
        Value::String(s) => {
            if s.contains("__CLAUDE_CLI__") {
                let replacement = if s.contains("'__CLAUDE_CLI__'") {
                    quoted
                } else {
                    cli
                };
                *s = s.replace("__CLAUDE_CLI__", replacement);
            }
        }
        Value::Array(items) => {
            for item in items {
                replace_cli_placeholder(item, cli, quoted);
            }
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                replace_cli_placeholder(v, cli, quoted);
            }
        }
        _ => {}
    }
}

fn same_model_selection(a: &Obj, b: &Obj) -> bool {
    get_str(a, "instanceId") == get_str(b, "instanceId")
        && get_str(a, "model") == get_str(b, "model")
        && get_str(a, "effort") == get_str(b, "effort")
        && get_str(a, "variant") == get_str(b, "variant")
}

fn is_control_char(ch: char) -> bool {
    ch.is_control()
}

fn valid_display_name(raw: Option<&Value>) -> Result<String, &'static str> {
    let Some(Value::String(s)) = raw else {
        return Err("Invalid input: expected string, received undefined");
    };
    let t = trim(s);
    let len = utf16_len(t);
    if len == 0 || len > 80 {
        return Err("Enter an account name (up to 80 characters).");
    }
    if t.chars().any(is_control_char) {
        return Err("Name cannot contain control characters");
    }
    Ok(t.to_owned())
}

fn valid_endpoint_base_url(raw: &str) -> Option<String> {
    let t = trim(raw);
    if t.is_empty() || utf16_len(t) > 2048 {
        return None;
    }
    let parsed = url::Url::parse(t).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(t.trim_end_matches('/').to_owned())
}

fn valid_aws_profile(raw: Option<&Value>) -> Result<String, &'static str> {
    let Some(Value::String(s)) = raw else {
        return Err("Invalid input: expected string, received undefined");
    };
    let t = trim(s);
    if t.is_empty()
        || t.len() > 128
        || !t.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'=' | b',' | b'@' | b'-')
        })
    {
        return Err("Enter the AWS profile name from this computer's ~/.aws config.");
    }
    Ok(t.to_owned())
}

fn valid_aws_region(raw: Option<&Value>) -> Result<String, &'static str> {
    let Some(Value::String(s)) = raw else {
        return Err("Invalid input: expected string, received undefined");
    };
    let t = trim(s);
    let parts: Vec<&str> = t.split('-').collect();
    let ok = parts.len() >= 3
        && parts[0].len() == 2
        && parts[0].bytes().all(|b| b.is_ascii_lowercase())
        && parts[parts.len() - 1].len() == 1
        && parts[parts.len() - 1].bytes().all(|b| b.is_ascii_digit())
        && parts[1..parts.len() - 1]
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase()));
    if !ok {
        return Err("Enter an AWS region, such as us-east-1.");
    }
    Ok(t.to_owned())
}

fn valid_claude_model_id(raw: Option<&Value>, label: &'static str) -> Result<String, &'static str> {
    let Some(Value::String(s)) = raw else {
        return Err("Invalid input: expected string, received undefined");
    };
    let t = trim(s);
    if t.is_empty()
        || t.len() > 160
        || !t.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-' | b'[' | b']')
        })
    {
        return Err(label);
    }
    if t == "default" {
        return Err("Claude Code reserves `default`; use the model id Bedrock serves.");
    }
    Ok(t.to_owned())
}

fn is_workers_ai_account_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl App {
    fn configured_instances_map(&self) -> Map<String, Value> {
        self.live_config_json()
            .get("instances")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    }

    fn known_instance_ids(&self) -> HashSet<String> {
        let mut ids: HashSet<String> = self.configured_instances_map().keys().cloned().collect();
        if let Ok(Value::Array(catalog)) = serde_json::from_str::<Value>(SEALED_CATALOG_JSON) {
            for item in catalog {
                if let Some(id) = item.get("instanceId").and_then(Value::as_str) {
                    ids.insert(id.to_owned());
                }
            }
        }
        ids
    }

    fn describe_sealed_instances(&self) -> Result<Vec<Value>, String> {
        let Some(claude_inst) = self.engines.get("claude") else {
            return Err("describing live non-fixture provider instances".to_owned());
        };
        if !claude_inst.is_fixture() {
            return Err("describing live non-fixture Claude CLI instance".to_owned());
        }
        let configured = self.configured_instances_map();
        let catalog: Vec<Value> = serde_json::from_str(SEALED_CATALOG_JSON)
            .map_err(|err| format!("parse instances catalog: {err}"))?;
        let catalog_ids: HashSet<String> = catalog
            .iter()
            .filter_map(|v| {
                v.get("instanceId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        // If any non-catalog custom instance or API key is present, fall back to 501 honestly.
        if configured.keys().any(|k| !catalog_ids.contains(k)) {
            return Err("describing custom/added provider instances".to_owned());
        }
        let cli_str = claude_inst.cli.to_string_lossy().to_string();
        let cli_quoted = shell_single_quote(&cli_str);
        let mut out = Vec::with_capacity(catalog.len());
        for mut item in catalog {
            let id = item
                .get("instanceId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if let Some(cfg_entry) = configured.get(&id).and_then(Value::as_object) {
                if cfg_entry.get("hidden") == Some(&Value::Bool(true)) {
                    continue;
                }
                if let Some(name) = cfg_entry.get("displayName").and_then(Value::as_str)
                    && let Some(obj) = item.as_object_mut()
                {
                    obj.insert("displayName".into(), Value::String(name.to_owned()));
                }
                if let Some(icon) = cfg_entry.get("icon")
                    && !icon.is_null()
                    && let Some(obj) = item.as_object_mut()
                {
                    obj.insert("icon".into(), icon.clone());
                }
            }
            if id == "claude" {
                replace_cli_placeholder(&mut item, &cli_str, &cli_quoted);
            }
            out.push(item);
        }
        Ok(out)
    }

    pub(super) fn get_instances(&self) -> Answer {
        match self.describe_sealed_instances() {
            Ok(instances) => json_answer(200, json!({ "instances": instances })),
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    pub(super) fn get_instances_hidden(&self) -> Answer {
        let configured = self.configured_instances_map();
        let mut hidden = Vec::new();
        for (id, entry) in configured {
            let Some(map) = entry.as_object() else {
                continue;
            };
            if map.get("hidden") != Some(&Value::Bool(true)) {
                continue;
            }
            let driver_kind = map.get("driver").and_then(Value::as_str).unwrap_or("");
            let display_name = map
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or(&id);
            hidden.push(json!({
                "instanceId": id,
                "driverKind": driver_kind,
                "displayName": display_name,
            }));
        }
        json_answer(200, json!({ "instances": hidden }))
    }

    pub(super) fn get_instances_ollama(&self, req: &Incoming<'_>) -> Answer {
        if !req.is_admin {
            return err_json(403, "Only the owner of this server can look for Ollama.");
        }
        let asked = param(req.query, "url")
            .map(|s| trim(&s).to_owned())
            .filter(|s| !s.is_empty());
        if let Some(raw) = asked {
            if valid_endpoint_base_url(&raw).is_none() {
                return err_json(
                    400,
                    "Enter an http or https address, such as http://127.0.0.1:11434.",
                );
            }
            return Answer::NotPorted("probing a custom Ollama URL".to_owned());
        }
        let addr: SocketAddr = ([127, 0, 0, 1], 11434).into();
        if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_err() {
            return json_answer(
                200,
                json!({
                    "status": {
                        "state": "not-running",
                        "url": "http://127.0.0.1:11434",
                        "models": [],
                    }
                }),
            );
        }
        Answer::NotPorted("querying a running local Ollama server".to_owned())
    }

    pub(super) fn get_health_engines(&self) -> Answer {
        match self.describe_sealed_instances() {
            Ok(instances) => {
                let available = instances
                    .iter()
                    .filter(|inst| {
                        inst.pointer("/snapshot/state").and_then(Value::as_str) == Some("available")
                    })
                    .count();
                json_answer(200, json!({ "app": "openmausbot", "engines": available }))
            }
            Err(reason) => Answer::NotPorted(reason),
        }
    }

    pub(super) fn get_cli_candidates(&self, req: &Incoming<'_>) -> Answer {
        let name = param(req.query, "name").unwrap_or_default();
        if name.is_empty() || name.contains('\n') || name.contains('\r') {
            return json_answer(200, json!({ "candidates": [] }));
        }
        if name.contains('/')
            || name.contains('\\')
            || (name.len() >= 2
                && name.as_bytes()[0].is_ascii_alphabetic()
                && name.as_bytes()[1] == b':')
        {
            return json_answer(200, json!({ "candidates": [name] }));
        }
        let mut out = Vec::new();
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                if dir.as_os_str().is_empty() {
                    continue;
                }
                let candidate = dir.join(&name);
                if Path::new(&candidate).exists() {
                    out.push(candidate.to_string_lossy().to_string());
                }
            }
        }
        json_answer(200, json!({ "candidates": out }))
    }

    pub(super) fn post_cli_test(&self, req: &Incoming<'_>) -> Answer {
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        let body = match read_body(req.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let cli = body
            .get("cli")
            .and_then(Value::as_str)
            .map(trim)
            .unwrap_or("");
        if cli.is_empty() || cli.contains('\n') || cli.contains('\r') {
            return err_json(400, "cli must be a non-empty path");
        }
        Answer::NotPorted("probing a local CLI executable via POST /api/cli-test".to_owned())
    }

    pub(super) fn get_decider_models(&self) -> Answer {
        let models: Vec<Value> = OPENROUTER_DECIDER_MODELS
            .iter()
            .map(|(id, name)| {
                json!({
                    "id": id,
                    "name": name,
                    "group": "recommended",
                    "api": "decisions",
                })
            })
            .collect();
        no_store(200, &json!({ "source": "builtin", "models": models }))
    }

    pub(super) fn post_decider_test(&self, req: &Incoming<'_>) -> Answer {
        let body = match read_body_limited(req.body_slice(), 8_192) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        if let Some(raw_key) = body.get("key")
            && !raw_key.is_string()
        {
            return err_json(400, "key must be a string");
        }
        let draft = body
            .get("key")
            .and_then(Value::as_str)
            .map(trim)
            .unwrap_or("");
        if utf16_len(draft) > MAX_DECIDER_KEY_LEN {
            return err_json(400, "That does not look like an API key.");
        }
        if let Some(raw_acct) = body.get("accountId") {
            let valid = raw_acct
                .as_str()
                .map(trim)
                .is_some_and(is_workers_ai_account_id);
            if !valid {
                return no_store(
                    400,
                    &json!({
                        "error": "A Cloudflare account ID is 32 letters and digits.",
                        "errorKey": "serverError.decider.accountId",
                    }),
                );
            }
        }
        if let Some(raw_model) = body.get("model") {
            let valid = raw_model
                .as_str()
                .is_some_and(|s| utf16_len(s) <= OPENROUTER_MODEL_ID_MAX);
            if !valid {
                return no_store(
                    400,
                    &json!({ "error": "model must be an OpenRouter model id" }),
                );
            }
        }
        let cfg = self.live_config_json();
        let has_saved_key = cfg
            .get("decider")
            .and_then(Value::as_object)
            .is_some_and(|d| {
                [
                    "key",
                    "openrouterKey",
                    "jevKey",
                    "workersAiToken",
                    "customKey",
                ]
                .iter()
                .any(|k| {
                    d.get(*k)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !trim(s).is_empty())
                })
            })
            || [
                "OMB_DECIDER_KEY",
                "OMB_OPENROUTER_API_KEY",
                "CLOUDFLARE_API_TOKEN",
            ]
            .iter()
            .any(|env_key| std::env::var(env_key).is_ok_and(|v| !trim(&v).is_empty()));
        if draft.is_empty() && !has_saved_key {
            return no_store(200, &json!({ "ok": false, "reason": "no_key" }));
        }
        Answer::NotPorted("testing a live decider key against an external API".to_owned())
    }

    pub(super) fn post_bot_threads_follow_model(&self, req: &Incoming<'_>, bot_id: &str) -> Answer {
        let mut store = self.store();
        let Some(bot) = store.bot(bot_id).cloned() else {
            return err_json(404, "no such bot");
        };
        let body = match read_body(req.body_slice()) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Value::Object(map) = body else {
            return err_json(400, "send {} or { threadIds }");
        };
        if map.keys().any(|k| k != "threadIds") {
            return err_json(400, "send {} or { threadIds }");
        }
        let listed: Option<HashSet<String>> = match map.get("threadIds") {
            None => None,
            Some(Value::Array(items)) if items.len() <= MAX_THREAD_IDS => {
                let mut set = HashSet::with_capacity(items.len());
                for item in items {
                    let Some(id) = item.as_str() else {
                        return err_json(400, "threadIds must be a list of this bot's thread ids");
                    };
                    set.insert(id.to_owned());
                }
                Some(set)
            }
            Some(_) => return err_json(400, "threadIds must be a list of this bot's thread ids"),
        };
        let tasks: Vec<Obj> = bot
            .get("tasks")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default();
        let task_ids: HashSet<String> = tasks
            .iter()
            .filter_map(|t| get_str(t, "threadId").map(str::to_owned))
            .collect();
        if let Some(Value::Array(items)) = map.get("threadIds") {
            for item in items {
                if let Some(id) = item.as_str()
                    && !task_ids.contains(id)
                {
                    return err_json(400, &format!("\"{id}\" is not one of this bot's threads"));
                }
            }
        }
        if truthy(get(&bot, "approvalGrant")) {
            return err_json(
                409,
                "wait for the approval-level change to finish before changing models",
            );
        }
        let bot_sel = get(&bot, "modelSelection")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut to_switch = Vec::new();
        let mut busy_count = 0usize;
        for task in &tasks {
            let Some(tid) = get_str(task, "threadId") else {
                continue;
            };
            if let Some(ref only) = listed
                && !only.contains(tid)
            {
                continue;
            }
            let Some(task_sel) = get(task, "modelSelection").and_then(Value::as_object) else {
                continue;
            };
            if same_model_selection(task_sel, &bot_sel) {
                continue;
            }
            if store.thread_busy(bot_id, tid) {
                busy_count += 1;
            } else {
                to_switch.push(tid.to_owned());
            }
        }
        let mut switched = 0usize;
        for tid in &to_switch {
            let mut patch = Obj::new();
            patch.insert("modelSelection".into(), undefined());
            if store.patch_task(bot_id, tid, &patch).is_ok() {
                switched += 1;
            }
        }
        let reply_bot = store.public_bot(bot_id).unwrap_or(Value::Null);
        json_answer(
            200,
            json!({
                "switched": switched,
                "busy": busy_count,
                "bot": reply_bot,
            }),
        )
    }

    pub(super) fn post_antigravity_accounts(&self, req: &Incoming<'_>) -> Answer {
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        let body = match read_body_limited(req.body_slice(), 8_192) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let invalid = || {
            err_json(
                400,
                "Enter an account name (up to 80 characters) and select an Antigravity provider.",
            )
        };
        let Value::Object(map) = body else {
            return invalid();
        };
        if map
            .keys()
            .any(|k| k != "displayName" && k != "sourceInstanceId")
        {
            return invalid();
        }
        if valid_display_name(map.get("displayName")).is_err() {
            return invalid();
        }
        let Some(src_id) = map
            .get("sourceInstanceId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && utf16_len(s) <= 200)
        else {
            return invalid();
        };
        let configured = self.configured_instances_map();
        let is_agy = configured
            .get(src_id)
            .and_then(Value::as_object)
            .and_then(|o| o.get("driver"))
            .and_then(Value::as_str)
            == Some("antigravityAgent");
        if !is_agy {
            return err_json(400, "Select a personal Antigravity provider.");
        }
        Answer::NotPorted("adding an Antigravity provider account".to_owned())
    }

    pub(super) fn post_chatgpt_accounts(&self, req: &Incoming<'_>) -> Answer {
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        let body = match read_body_limited(req.body_slice(), 8_192) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let invalid = || err_json(400, "Enter an account name (up to 80 characters).");
        let Value::Object(map) = body else {
            return invalid();
        };
        if map.len() != 1 || valid_display_name(map.get("displayName")).is_err() {
            return invalid();
        }
        Answer::NotPorted("adding a ChatGPT provider account".to_owned())
    }

    pub(super) fn post_claude_accounts(&self, req: &Incoming<'_>) -> Answer {
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        let body = match read_body_limited(req.body_slice(), 8_192) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let invalid = || {
            err_json(
                400,
                "Enter an account name (up to 80 characters) and an optional configuration directory.",
            )
        };
        let Value::Object(map) = body else {
            return invalid();
        };
        if map.keys().any(|k| k != "displayName" && k != "configDir")
            || valid_display_name(map.get("displayName")).is_err()
        {
            return invalid();
        }
        if let Some(dir) = map.get("configDir") {
            let ok = dir
                .as_str()
                .is_some_and(|s| utf16_len(s) <= 4096 && !s.chars().any(is_control_char));
            if !ok {
                return invalid();
            }
        }
        Answer::NotPorted("adding a Claude provider account".to_owned())
    }

    pub(super) fn post_claude_bedrock(&self, req: &Incoming<'_>) -> Answer {
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        let body = match read_body_limited(req.body_slice(), 16_384) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Value::Object(map) = body else {
            return err_json(400, "Invalid input: expected object, received undefined");
        };
        if let Err(msg) = valid_display_name(map.get("displayName")) {
            return err_json(400, msg);
        }
        if let Err(msg) = valid_aws_profile(map.get("awsProfile")) {
            return err_json(400, msg);
        }
        if let Err(msg) = valid_aws_region(map.get("awsRegion")) {
            return err_json(400, msg);
        }
        if let Err(msg) =
            valid_claude_model_id(map.get("model"), "Use the model id Bedrock serves.")
        {
            return err_json(400, msg);
        }
        Answer::NotPorted("adding a Claude Bedrock instance".to_owned())
    }

    pub(super) fn post_agent_endpoint(&self, req: &Incoming<'_>, codex: bool) -> Answer {
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        let body = match read_body_limited(req.body_slice(), 16_384) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Value::Object(map) = body else {
            return err_json(
                400,
                if codex {
                    "Invalid input: expected object, received undefined"
                } else {
                    "Enter a name, an http(s) base URL, an API key."
                },
            );
        };
        if let Err(msg) = valid_display_name(map.get("displayName")) {
            return err_json(
                400,
                if codex {
                    msg
                } else {
                    "Enter a name, an http(s) base URL, an API key."
                },
            );
        }
        let url_ok = map
            .get("baseUrl")
            .and_then(Value::as_str)
            .and_then(valid_endpoint_base_url)
            .is_some();
        if !url_ok {
            return err_json(
                400,
                if codex {
                    "Invalid input: expected string, received undefined"
                } else {
                    "Enter a name, an http(s) base URL, an API key."
                },
            );
        }
        let token_ok = map.get("token").and_then(Value::as_str).is_some_and(|s| {
            let t = trim(s);
            let len = utf16_len(t);
            len > 0 && len <= 4096 && !t.chars().any(is_control_char)
        });
        if !token_ok {
            return err_json(
                400,
                if codex {
                    "Invalid input: expected string, received undefined"
                } else {
                    "Enter a name, an http(s) base URL, an API key."
                },
            );
        }
        Answer::NotPorted(if codex {
            "adding a Codex endpoint instance".to_owned()
        } else {
            "adding a Claude endpoint instance".to_owned()
        })
    }

    pub(super) fn post_openai_compat(&self, req: &Incoming<'_>) -> Answer {
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        let body = match read_body_limited(req.body_slice(), 8_192) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let invalid = || {
            err_json(
                400,
                "Enter a display name (up to 80 characters), a base URL and an API key.",
            )
        };
        let Value::Object(map) = body else {
            return invalid();
        };
        if map.keys().any(|k| {
            !matches!(
                k.as_str(),
                "displayName" | "url" | "key" | "models" | "catalog"
            )
        }) {
            return invalid();
        }
        let name_ok = map
            .get("displayName")
            .and_then(Value::as_str)
            .is_some_and(|s| {
                let len = utf16_len(trim(s));
                len > 0 && len <= 80
            });
        let url_ok = map
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|s| utf16_len(s) <= 512);
        let key_ok = map.get("key").and_then(Value::as_str).is_some_and(|s| {
            let len = utf16_len(trim(s));
            len > 0 && len <= 4096
        });
        if !name_ok || !url_ok || !key_ok {
            return invalid();
        }
        Answer::NotPorted("adding an OpenAI-compatible provider instance".to_owned())
    }

    pub(super) fn patch_instance(&self, req: &Incoming<'_>, instance_id: &str) -> Answer {
        if let Err(ans) = check_company_readonly(instance_id) {
            return ans;
        }
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        let body = match read_body_limited(req.body_slice(), 16_384) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let invalid = || {
            json_answer(
                400,
                json!({
                    "error": "Supply a valid CLI path, account name, configuration directory, boolean tools setting or a reply wait of 1 to 60 minutes.",
                    "errorKey": "serverError.instance.settingsInvalid",
                }),
            )
        };
        let Value::Object(map) = body else {
            return invalid();
        };
        if map.is_empty()
            || map.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "cli"
                        | "displayName"
                        | "configDir"
                        | "tools"
                        | "hidden"
                        | "replyWaitMinutes"
                        | "models"
                        | "url"
                        | "apiKey"
                )
            })
        {
            return invalid();
        }
        if let Some(v) = map.get("cli")
            && !v
                .as_str()
                .is_some_and(|s| utf16_len(s) <= 4096 && !s.chars().any(is_control_char))
        {
            return invalid();
        }
        if let Some(v) = map.get("displayName")
            && valid_display_name(Some(v)).is_err()
        {
            return invalid();
        }
        if let Some(v) = map.get("tools")
            && !v.is_boolean()
        {
            return invalid();
        }
        if let Some(v) = map.get("hidden")
            && !v.is_boolean()
        {
            return invalid();
        }
        if let Some(v) = map.get("replyWaitMinutes")
            && !v.is_null()
            && !v.as_i64().is_some_and(|n| (1..=60).contains(&n))
        {
            return invalid();
        }
        if !self.known_instance_ids().contains(instance_id) {
            return err_json(404, &format!("unknown instance \"{instance_id}\""));
        }
        Answer::NotPorted("patching provider instance settings".to_owned())
    }

    pub(super) fn delete_instance(&self, instance_id: &str) -> Answer {
        if let Err(ans) = check_company_readonly(instance_id) {
            return ans;
        }
        if !self.known_instance_ids().contains(instance_id) {
            return err_json(404, "unknown instance");
        }
        let added = instance_id.starts_with("chatgpt-")
            || instance_id.starts_with("antigravity-")
            || instance_id.starts_with("endpoint-")
            || instance_id.starts_with("claude-")
            || instance_id.starts_with("codex-");
        if !added {
            return err_json(
                400,
                "Only added accounts and custom endpoints can be removed here.",
            );
        }
        Answer::NotPorted("deleting an added provider instance".to_owned())
    }

    pub(super) fn patch_instance_icon(&self, req: &Incoming<'_>, instance_id: &str) -> Answer {
        if let Err(ans) = check_company_readonly(instance_id) {
            return ans;
        }
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        let body = match read_body_limited(req.body_slice(), 192 * 1024) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Value::Object(map) = body else {
            return err_json(400, "Invalid input: expected object, received undefined");
        };
        let Some(icon_val) = map.get("icon") else {
            return err_json(400, "Invalid input: expected object, received undefined");
        };
        if map.len() != 1 {
            return err_json(
                400,
                "Choose a built-in icon or upload a PNG, JPEG, or WebP image up to 128 KB.",
            );
        }
        if !icon_val.is_null() {
            let valid_icon = icon_val
                .as_object()
                .is_some_and(|ic| match get_str(ic, "kind") {
                    Some("preset") => ic.len() == 2 && get_str(ic, "preset").is_some(),
                    Some("custom") => ic.len() == 2 && get_str(ic, "dataUrl").is_some(),
                    _ => false,
                });
            if !valid_icon {
                return err_json(
                    400,
                    "Choose a built-in icon or upload a PNG, JPEG, or WebP image up to 128 KB.",
                );
            }
        }
        if !self.known_instance_ids().contains(instance_id) {
            return err_json(404, &format!("unknown instance \"{instance_id}\""));
        }
        Answer::NotPorted("saving provider instance icon".to_owned())
    }

    pub(super) fn patch_agent_endpoint(
        &self,
        req: &Incoming<'_>,
        instance_id: &str,
        codex: bool,
    ) -> Answer {
        if let Err(ans) = check_company_readonly(instance_id) {
            return ans;
        }
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        let body = match read_body_limited(req.body_slice(), 16_384) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Value::Object(map) = body else {
            return err_json(400, "Check the address and API key.");
        };
        if map.is_empty() {
            return err_json(400, "Check the address and API key.");
        }
        Answer::NotPorted(if codex {
            "patching a Codex endpoint instance".to_owned()
        } else {
            "patching a Claude endpoint instance".to_owned()
        })
    }

    pub(super) fn patch_claude_bedrock(&self, req: &Incoming<'_>, instance_id: &str) -> Answer {
        if let Err(ans) = check_company_readonly(instance_id) {
            return ans;
        }
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        let body = match read_body_limited(req.body_slice(), 16_384) {
            Ok(body) => body,
            Err(answer) => return answer,
        };
        let Value::Object(map) = body else {
            return err_json(400, "Check the AWS profile, region and models.");
        };
        if map.is_empty() {
            return err_json(400, "No settings supplied");
        }
        Answer::NotPorted("patching a Claude Bedrock instance".to_owned())
    }

    pub(super) fn post_instance_claude_update(
        &self,
        req: &Incoming<'_>,
        instance_id: &str,
    ) -> Answer {
        if let Err(ans) = check_company_readonly(instance_id) {
            return ans;
        }
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        if let Err(ans) = read_body(req.body_slice()) {
            return ans;
        }
        if !self.known_instance_ids().contains(instance_id) {
            return err_json(404, "no such provider instance");
        }
        if instance_id != "claude"
            && instance_id != "claudeApi"
            && !instance_id.starts_with("claude-")
        {
            return err_json(400, "only Claude Code instances can be updated here");
        }
        Answer::NotPorted("running Claude CLI self-update".to_owned())
    }

    pub(super) fn get_instance_auth_status(&self, _instance_id: &str) -> Answer {
        no_store(
            404,
            &json!({
                "error": "This sign-in is no longer available in this browser. Start a new sign-in."
            }),
        )
    }

    pub(super) fn post_instance_action(
        &self,
        req: &Incoming<'_>,
        instance_id: &str,
        action: &str,
    ) -> Answer {
        if let Err(ans) = check_company_readonly(instance_id) {
            return ans;
        }
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        let known = self.known_instance_ids().contains(instance_id);
        match action {
            "check" | "refresh-models" => {
                if !known {
                    return err_json(404, "unknown instance");
                }
                Answer::NotPorted(format!("provider instance action {action}"))
            }
            "install" => {
                if !known {
                    return err_json(
                        404,
                        "Installing this engine from Settings is not available on this server. Use the install command on the machine running OpenMausBot.",
                    );
                }
                Answer::NotPorted("installing a provider engine runtime".to_owned())
            }
            "auth/start" | "auth/sign-out" => {
                if !known {
                    return no_store(404, &json!({ "error": "unknown instance" }));
                }
                Answer::NotPorted(format!("provider instance action {action}"))
            }
            "auth/complete" => {
                let body = match read_body(req.body_slice()) {
                    Ok(body) => body,
                    Err(answer) => return answer,
                };
                let flow_id = body.get("flowId").and_then(Value::as_str).unwrap_or("");
                let cb = body
                    .get("callbackUrl")
                    .and_then(Value::as_str)
                    .or_else(|| body.get("code").and_then(Value::as_str))
                    .unwrap_or("");
                if flow_id.is_empty() || cb.is_empty() {
                    return no_store(
                        400,
                        &json!({ "error": "flowId and a code or callbackUrl are required" }),
                    );
                }
                no_store(
                    404,
                    &json!({
                        "error": "This sign-in is no longer available in this browser. Start a new sign-in."
                    }),
                )
            }
            "auth/cancel" => {
                if let Err(answer) = read_body_limited(req.body_slice(), 4_096) {
                    return answer;
                }
                no_store(
                    404,
                    &json!({
                        "error": "This sign-in is no longer available in this browser. Start a new sign-in."
                    }),
                )
            }
            _ => Answer::NotPorted(format!("provider instance action {action}")),
        }
    }

    pub(super) fn get_instance_leftover_files(&self, instance_id: &str) -> Answer {
        let is_agy = self
            .configured_instances_map()
            .get(instance_id)
            .and_then(Value::as_object)
            .and_then(|o| o.get("driver"))
            .and_then(Value::as_str)
            == Some("antigravityAgent");
        if !is_agy {
            return err_json(404, "Only Antigravity has leftover files to clear.");
        }
        Answer::NotPorted("scanning Antigravity leftover temp folders".to_owned())
    }

    pub(super) fn post_instance_leftover_files_remove(
        &self,
        req: &Incoming<'_>,
        instance_id: &str,
    ) -> Answer {
        if let Err(ans) = require_json_ct(req) {
            return ans;
        }
        if let Err(ans) = read_body_limited(req.body_slice(), 4_096) {
            return ans;
        }
        let is_agy = self
            .configured_instances_map()
            .get(instance_id)
            .and_then(Value::as_object)
            .and_then(|o| o.get("driver"))
            .and_then(Value::as_str)
            == Some("antigravityAgent");
        if !is_agy {
            return err_json(404, "Only Antigravity has leftover files to clear.");
        }
        Answer::NotPorted("removing Antigravity leftover temp folders".to_owned())
    }
}
